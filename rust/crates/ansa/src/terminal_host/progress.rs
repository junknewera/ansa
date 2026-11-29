//! Transient, operation-scoped samples from the attached foreground command.
use super::protocol::Id;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Observation {
    pub operation: Id,
    pub running: bool,
    pub elapsed_secs: u64,
    pub last_output_secs_ago: Option<u64>,
    pub cpu_ticks_delta: Option<u64>,
    pub disk_bytes_delta: Option<u64>,
}

impl Observation {
    pub(crate) fn to_json(&self) -> crate::session::Result<crate::protocol::json::Json> {
        crate::protocol::json::Json::parse(
            &serde_json::to_string(self).map_err(|_| "terminal_observation")?,
        )
    }

    pub(crate) fn answer(&self, question: &str, command: &str) -> String {
        let command: String = command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(100)
            .collect();
        if question
            .chars()
            .any(|c| ('А'..='я').contains(&c) || c == 'ё')
        {
            let stage = if self.running {
                "Выполняется"
            } else {
                "Запускается"
            };
            let output = self.last_output_secs_ago.map_or_else(
                || "Вывода пока нет.".into(),
                |s| format!("Последний вывод {s} с назад."),
            );
            let activity = self.sample_text(true);
            format!(
                "{stage} `{command}`, прошло {} с. {output} {activity}. Оценки оставшегося времени пока нет.",
                self.elapsed_secs
            )
        } else {
            let stage = if self.running { "Running" } else { "Starting" };
            format!(
                "{stage} `{command}` · {} s elapsed · {}. Remaining time unknown.",
                self.elapsed_secs,
                self.activity()
            )
        }
    }

    pub(crate) fn activity(&self) -> String {
        let output = self.last_output_secs_ago.map_or_else(
            || "no output yet".to_owned(),
            |seconds| format!("last output {seconds} s ago"),
        );
        format!("{output} · {}", self.sample_text(false))
    }

    fn sample_text(&self, russian: bool) -> String {
        match (self.cpu_ticks_delta, self.disk_bytes_delta) {
            (None, None) if russian => "Пока нет замера CPU и I/O".into(),
            (None, None) => "CPU/I/O sample unavailable".into(),
            (Some(0), Some(0)) if russian => "За последний замер CPU и I/O без изменений".into(),
            (Some(0), Some(0)) => "no observed CPU/I/O change".into(),
            (cpu, disk) => [
                cpu.map(|n| format!("CPU +{n} {}", if russian { "тиков" } else { "ticks" })),
                disk.map(|n| format!("I/O +{n} {}", if russian { "Б" } else { "B" })),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · "),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Monitor(std::sync::Arc<std::sync::Mutex<Option<TimedSample>>>);

struct TimedSample {
    observed: std::time::Instant,
    value: Observation,
}

impl Monitor {
    pub fn publish(&self, observation: Observation) {
        *self.0.lock().expect("terminal observation") = Some(TimedSample {
            observed: std::time::Instant::now(),
            value: observation,
        });
    }

    pub fn dispatched(&self, operation: &str) {
        let Ok(id) = Id::try_from(operation.to_owned()) else {
            return;
        };
        let mut sample = self.0.lock().expect("terminal observation");
        if sample.as_ref().is_none_or(|s| s.value.operation != id) {
            *sample = Some(TimedSample {
                observed: std::time::Instant::now(),
                value: Observation {
                    operation: id,
                    running: false,
                    elapsed_secs: 0,
                    last_output_secs_ago: None,
                    cpu_ticks_delta: None,
                    disk_bytes_delta: None,
                },
            });
        }
    }

    pub fn get(&self, operation: &str) -> Option<Observation> {
        let sample = self.0.lock().ok()?;
        let sample = sample
            .as_ref()
            .filter(|sample| sample.value.operation.as_str() == operation)?;
        let mut value = sample.value.clone();
        let age = sample.observed.elapsed().as_secs();
        value.elapsed_secs = value.elapsed_secs.saturating_add(age);
        value.last_output_secs_ago = value.last_output_secs_ago.map(|s| s.saturating_add(age));
        Some(value)
    }
}

// Only a standalone status query bypasses steering. Mixed questions and
// instructions still reach the model at the normal tool boundary.
pub(crate) fn status_intent(text: &str) -> Option<bool> {
    let mut found = false;
    let mut mixed = false;
    for clause in text
        .split(['?', '!', ';', '.', ',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if status_question(clause) {
            found = true
        } else {
            mixed = true
        }
    }
    found.then_some(!mixed)
}

fn status_question(text: &str) -> bool {
    let words = text.to_lowercase().replace('ё', "е");
    let words = words
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter(|w| !matches!(*w, "please" | "пожалуйста"))
        .collect::<Vec<_>>()
        .join(" ");
    matches!(
        words.as_str(),
        "статус"
            | "какой статус"
            | "что там"
            | "ну что там"
            | "че там"
            | "ну че там"
            | "что там еще долго"
            | "еще долго"
            | "долго еще"
            | "еще долго ждать"
            | "долго еще ждать"
            | "сколько еще"
            | "сколько осталось"
            | "что происходит"
            | "как дела"
            | "как там"
            | "как сборка"
            | "сборка еще идет"
            | "как там сборка"
            | "как продвигается"
            | "как продвигается сборка"
            | "как идет работа"
            | "что с прогрессом"
            | "сколько времени осталось"
            | "как идет сборка"
            | "status"
            | "progress"
            | "how is the build going"
            | "is the build still running"
            | "is the build making progress"
            | "what is the progress"
            | "status update"
            | "what s the status"
            | "what is the status"
            | "any updates"
            | "any update"
            | "still running"
            | "is it still running"
            | "how long"
            | "how much longer"
            | "how long is left"
            | "how s it going"
            | "what s happening"
            | "eta"
    )
}

#[cfg(test)]
#[test]
fn status_questions_do_not_consume_additional_instructions() {
    assert_eq!(status_intent("Ну чё там, долго ещё ждать?"), Some(true));
    assert_eq!(status_intent("Статус, потом запусти тесты"), Some(false));
    assert_eq!(
        status_intent("How is the build going? Check the README."),
        Some(false)
    );
    assert_eq!(status_intent("Расскажи, что там в README"), None);
}
