//! Presentation of the managed shell. Only the worker's own command echo can
//! attach a token to a VT cell. History, cursor motion and overwrites then move
//! or erase the annotation together with the text.
use super::{Exit, MAX_ROWS};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum CommandToken {
    Program,
    Flag,
    Argument,
    Operator,
}

impl CommandToken {
    // Native program output is fed through EscapeFilter::plain_output.
    // These indices belong to the private parser, never to the user's theme.
    fn marker(self) -> &'static [u8] {
        match self {
            Self::Program => b"\x1b[31m",
            Self::Flag => b"\x1b[32m",
            Self::Argument => b"\x1b[33m",
            Self::Operator => b"\x1b[34m",
        }
    }

    fn from_cell(cell: &vt100::Cell) -> Option<Self> {
        match cell.fgcolor() {
            vt100::Color::Idx(1) => Some(Self::Program),
            vt100::Color::Idx(2) => Some(Self::Flag),
            vt100::Color::Idx(3) => Some(Self::Argument),
            vt100::Color::Idx(4) => Some(Self::Operator),
            _ => None,
        }
    }
}

fn space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n')
}

fn operator(ch: char) -> bool {
    matches!(ch, '|' | '&' | ';' | '(' | ')' | '<' | '>')
}

fn word_end(text: &str) -> usize {
    let mut quote = None;
    let mut escaped = false;
    for (at, ch) in text.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' && quote != Some('\'') {
            escaped = true;
        } else if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"' | '`') {
            quote = Some(ch);
        } else if space(ch) || operator(ch) {
            return at;
        }
    }
    text.len()
}

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|ch: char| ch.is_ascii_digit())
            && name
                .bytes()
                .all(|ch| ch == b'_' || ch.is_ascii_alphanumeric())
    })
}

pub(super) fn echo(parser: &mut vt100::Parser<impl vt100::Callbacks>, command: &str) {
    let mut source = command;
    let mut program = true;
    let mut flags = true;
    let mut redirect = false;
    parser.process(b"\x1b[0m$ ");
    while let Some(ch) = source.chars().next() {
        let (length, token) = if space(ch) {
            if ch == '\n' {
                program = true;
                flags = true;
                redirect = false;
            }
            (ch.len_utf8(), None)
        } else if operator(ch) {
            let op = [
                "&>>", "<<<", ";;&", "<<-", "&&", "||", "|&", ";;", ";&", ">>", "<<", "<&", ">&",
                "<>", ">|", "&>",
            ]
            .into_iter()
            .find(|op| source.starts_with(op))
            .unwrap_or(&source[..ch.len_utf8()]);
            redirect = op.contains(['<', '>']);
            if !redirect {
                program = true;
                flags = true;
            }
            (op.len(), Some(CommandToken::Operator))
        } else {
            let end = word_end(source);
            let word = &source[..end];
            let token = if redirect {
                redirect = false;
                CommandToken::Argument
            } else if program && !assignment(word) {
                program = false;
                CommandToken::Program
            } else if flags && word.starts_with('-') && word.len() > 1 {
                flags = word != "--";
                CommandToken::Flag
            } else {
                CommandToken::Argument
            };
            (end, Some(token))
        };
        let (part, next) = source.split_at(length);
        parser.process(token.map_or(b"\x1b[0m" as &[u8], CommandToken::marker));
        parser.process(part.replace('\n', "\r\n").as_bytes());
        source = next;
    }
    parser.process(b"\x1b[0m\r\n");
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub(crate) struct Anchor {
    row: usize,
    column: u16,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct ViewQuery {
    pub width: usize,
    pub height: usize,
    // Absolute physical grid position previously displayed, and visual lines
    // scrolled since that paint. This survives changes in wrap width.
    pub top: Option<(Anchor, isize)>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Viewport {
    pub scroll: usize,
    pub history: usize,
    pub anchor: Anchor,
    pub height: usize,
    pub text: String,
    pub styles: Vec<(usize, usize, CommandToken)>,
    pub exit: Option<Exit>,
}

fn select_row(screen: &mut vt100::Screen, retained: usize, row: usize) -> u16 {
    screen.set_scrollback(retained.saturating_sub(row));
    row.saturating_sub(retained) as u16
}

fn row_anchors(screen: &mut vt100::Screen, discarded: usize, width: u16) -> Vec<Anchor> {
    let retained = screen.scrollback_len();
    let columns = screen.size().1.get();
    let live = screen
        .rows(0, columns)
        .enumerate()
        .filter(|(_, line)| !line.is_empty())
        .last()
        .map(|(row, _)| row);
    let count = retained + live.map_or(0, |last| last + 1);
    let mut anchors = Vec::with_capacity(count);
    for index in 0..count {
        let row = discarded + index;
        anchors.push(Anchor { row, column: 0 });
        if width >= columns {
            continue;
        }
        let slot = select_row(screen, retained, index);
        let length = (0..columns)
            .rev()
            .find(|&col| {
                screen
                    .cell(slot, col)
                    .is_some_and(|cell| cell.has_contents() || cell.is_wide_continuation())
            })
            .map_or(0, |col| col + 1);
        let mut col = 0;
        while col + width < length {
            let mut next = col + width;
            if width > 1
                && screen
                    .cell(slot, next)
                    .is_some_and(vt100::Cell::is_wide_continuation)
            {
                next -= 1;
            }
            anchors.push(Anchor { row, column: next });
            col = next;
        }
    }
    anchors
}

fn append_row(screen: &vt100::Screen, row: u16, start: u16, end: u16, page: &mut Viewport) {
    let mut position = start;
    let mut last_token = None;
    for col in start..end {
        let Some(cell) = screen.cell(row, col).filter(|cell| cell.has_contents()) else {
            continue;
        };
        if col > position {
            page.text
                .extend(std::iter::repeat_n(' ', usize::from(col - position)));
            last_token = None;
        }
        let at = page.text.len();
        page.text.extend(
            cell.contents()
                .chars()
                .map(|ch| if ch.is_control() { '\u{fffd}' } else { ch }),
        );
        let token = CommandToken::from_cell(cell);
        if let Some(token) = token {
            if last_token == Some(token) {
                page.styles.last_mut().expect("previous token").1 = page.text.len();
            } else {
                page.styles.push((at, page.text.len(), token));
            }
        }
        last_token = token;
        position = col + if cell.is_wide() { 2 } else { 1 };
    }
}

pub(super) fn viewport(screen: &mut vt100::Screen, discarded: usize, query: ViewQuery) -> Viewport {
    let (rows, columns) = screen.size();
    let width = query.width.clamp(1, usize::from(columns.get())) as u16;
    let height = query.height.clamp(1, usize::from(MAX_ROWS));
    let retained = screen.scrollback_len();
    let anchors = row_anchors(screen, discarded, width);
    let history = if screen.alternate_screen() {
        0
    } else {
        anchors.len().saturating_sub(height)
    };
    let top = query.top.map_or(history, |(at, shift)| {
        anchors
            .partition_point(|a| *a <= at)
            .saturating_sub(1)
            .saturating_add_signed(shift)
            .min(history)
    });
    let mut page = Viewport {
        scroll: history - top,
        history,
        anchor: anchors.get(top).copied().unwrap_or(Anchor {
            row: discarded,
            column: 0,
        }),
        height: 0,
        text: String::new(),
        styles: Vec::new(),
        exit: None,
    };
    let physical_end = discarded + retained + usize::from(rows.get());
    let blank_row = anchors.last().map_or(discarded, |last| last.row + 1);
    for index in top..top + height {
        let at = anchors.get(index).copied().unwrap_or(Anchor {
            row: blank_row + index.saturating_sub(anchors.len()),
            column: 0,
        });
        if at.row >= physical_end {
            break;
        }
        let end = anchors
            .get(index + 1)
            .filter(|next| next.row == at.row)
            .map_or(columns.get(), |next| next.column);
        let slot = select_row(screen, retained, at.row - discarded);
        if page.height > 0 {
            page.text.push('\n');
        }
        append_row(screen, slot, at.column, end, &mut page);
        page.height += 1;
    }
    screen.set_scrollback(0);
    page
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontend::terminal_pane::EscapeFilter;

    #[test]
    fn colored_output_cannot_impersonate_an_echo_and_redraw_removes_tokens() {
        let mut parser = vt100::Parser::new(5.try_into().unwrap(), 50.try_into().unwrap(), 16);
        echo(&mut parser, r#"rg -n "a | b" src|head"#);
        let mut untrusted = EscapeFilter::plain_output();
        untrusted.process(b"\x1b[31m$ git status\x1b[0m\r\n", &mut parser);
        let query = ViewQuery {
            height: 5,
            width: 50,
            top: None,
        };
        let page = viewport(parser.screen_mut(), 0, query);
        let tokens: Vec<_> = page
            .styles
            .iter()
            .map(|&(begin, end, kind)| (&page.text[begin..end], kind))
            .collect();
        use CommandToken::*;
        assert_eq!(
            tokens,
            [
                ("rg", Program),
                ("-n", Flag),
                (r#""a | b""#, Argument),
                ("src", Argument),
                ("|", Operator),
                ("head", Program)
            ]
        );
        assert!(page.text.contains("$ git status"));
        untrusted.process(b"\x1b[1;1H\x1b[2K$ git status\r\n", &mut parser);
        let page = viewport(parser.screen_mut(), 0, query);
        assert!(page.styles.is_empty());
        assert!(page.text.starts_with("$ git status\n$ git status"));
    }
}
