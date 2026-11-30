//! Pin local regular files under an installed skill. All traversal is relative to
//! already-open directory descriptors. Reads by the model use only the saved index.
use super::{BodyStamp, PAGE_BYTES, Result, digest_ok, publish, sha256, suffix, valid_text};
use ansa_linux::{fs, local};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
    sync::Mutex,
};

fn copy_hash(source: &mut File, target: &mut impl Write) -> io::Result<String> {
    let stamp = BodyStamp::read(source)?;
    source.rewind()?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 16384];
    let mut bounded = source.take(stamp.len);
    loop {
        let count = bounded.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        target.write_all(&buffer[..count])?;
    }
    if bounded.limit() != 0 || BodyStamp::read(bounded.into_inner())? != stamp {
        return Err(io::Error::other("skill_source_changed"));
    }
    Ok(hash
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn pin_file(store: &File, mut file: File) -> io::Result<String> {
    let digest = copy_hash(&mut file, &mut io::sink())?;
    let name = format!("resource-{digest}");
    let verify = || -> io::Result<bool> {
        let Some(mut existing) = local::open_private_read(store, &name)? else {
            return Ok(false);
        };
        if copy_hash(&mut existing, &mut io::sink())? != digest {
            return Err(io::Error::other("skill_snapshot_digest"));
        }
        Ok(true)
    };
    if !verify()? {
        match local::create_immutable_with(
            store,
            &name,
            &suffix().map_err(io::Error::other)?,
            |target| {
                if copy_hash(&mut file, target)? != digest {
                    return Err(io::Error::other("skill_source_changed"));
                }
                Ok(())
            },
        ) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && verify()? => {}
            Err(e) => return Err(e),
        }
    }
    Ok(digest)
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.chars().any(char::is_control)
        && !path
            .split('/')
            .any(|part| matches!(part, "" | "." | ".." | ".git"))
        && !fs::protected_path(Path::new(path))
}

pub(super) fn pin(store: &File, folder: &File, owner: u32) -> Result<Option<String>> {
    let mut index = BTreeMap::new();
    let root = fs::directory_entries(
        folder.try_clone().map_err(|_| "skill_resource_scan")?,
        false,
    )
    .map_err(|_| "skill_resource_scan")?;
    let mut pending = vec![(String::new(), root)];
    while let Some((prefix, mut directory)) = pending.pop() {
        let before = directory.metadata().map_err(|_| "skill_resource_scan")?;
        while let Some(entry) = directory.next() {
            let entry = entry.map_err(|_| "skill_resource_scan")?;
            let Some(name) = entry.name.to_str() else {
                continue;
            };
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if path == "SKILL.md" || !valid_path(&path) || entry.symlink {
                continue;
            }
            if entry.directory {
                let child = directory
                    .open_child(&entry.name)
                    .map_err(|_| "skill_resource_directory")?;
                let meta = child.metadata().map_err(|_| "skill_resource_directory")?;
                if meta.uid() == owner && meta.mode() & 0o022 == 0 {
                    pending.push((path, child));
                }
            } else if entry.regular {
                let file = directory
                    .open_regular(&entry.name)
                    .map_err(|_| "skill_resource_file")?;
                let meta = file.metadata().map_err(|_| "skill_resource_file")?;
                if meta.uid() == owner && meta.mode() & 0o022 == 0 {
                    index.insert(
                        path,
                        pin_file(store, file).map_err(|_| "skill_resource_publish")?,
                    );
                }
            }
        }
        let after = directory.metadata().map_err(|_| "skill_resource_scan")?;
        if (before.ctime(), before.ctime_nsec()) != (after.ctime(), after.ctime_nsec()) {
            return Err("skill_source_changed");
        }
    }
    if index.is_empty() {
        return Ok(None);
    }
    let encoded = serde_json::to_vec(&index).map_err(|_| "skill_resource_index")?;
    let digest = sha256(&encoded);
    publish(store, &format!("resources-{digest}"), &encoded)?;
    Ok(Some(digest))
}

pub(super) fn read(
    store: &File,
    index: &str,
    path: &str,
    offset: usize,
    verified: &Mutex<BTreeMap<String, BodyStamp>>,
) -> Result<serde_json::Value> {
    if !valid_path(path) {
        return Err("skill_resource_path");
    }
    let mut manifest = local::open_private_read(store, &format!("resources-{index}"))
        .map_err(|_| "skill_resource_index")?
        .ok_or("skill_resource_index")?;
    if copy_hash(&mut manifest, &mut io::sink()).map_err(|_| "skill_resource_index")? != index {
        return Err("skill_snapshot_digest");
    }
    manifest.rewind().map_err(|_| "skill_resource_index")?;
    let paths: BTreeMap<String, String> =
        serde_json::from_reader(manifest).map_err(|_| "skill_resource_index")?;
    let digest = paths.get(path).ok_or("skill_resource_missing")?;
    if !digest_ok(digest) {
        return Err("skill_resource_index");
    }
    let mut file = local::open_private_read(store, &format!("resource-{digest}"))
        .map_err(|_| "skill_resource_file")?
        .ok_or("skill_resource_missing")?;
    let stamp = BodyStamp::read(&file).map_err(|_| "skill_resource_file")?;
    if verified
        .lock()
        .map_err(|_| "skill_resource_file")?
        .get(digest)
        != Some(&stamp)
    {
        if copy_hash(&mut file, &mut io::sink()).map_err(|_| "skill_resource_file")? != *digest {
            return Err("skill_snapshot_digest");
        }
        verified
            .lock()
            .map_err(|_| "skill_resource_file")?
            .insert(digest.clone(), stamp);
    }
    let total = usize::try_from(stamp.len).map_err(|_| "skill_resource_size")?;
    let available = total.checked_sub(offset).ok_or("harness_skill_offset")?;
    let mut bytes = vec![0; available.min(PAGE_BYTES)];
    file.read_exact_at(&mut bytes, offset as u64)
        .map_err(|_| "skill_resource_file")?;
    if BodyStamp::read(&file).map_err(|_| "skill_resource_file")? != stamp {
        return Err("skill_snapshot_digest");
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => Some(text),
        Err(e) if available > PAGE_BYTES && e.error_len().is_none() && e.valid_up_to() > 0 => {
            std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()
        }
        _ => None,
    };
    let (encoding, body, used) = match text.filter(|s| valid_text(s)) {
        Some(text) => ("utf8", text.to_owned(), text.len()),
        None => ("base64", STANDARD.encode(&bytes), bytes.len()),
    };
    let next = offset + used;
    Ok(
        serde_json::json!({"path":path, "sha256":digest, "encoding":encoding, "body":body, "offset":offset, "next_offset":(next<total).then_some(next)}),
    )
}
