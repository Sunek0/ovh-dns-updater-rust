//! One log line per event on stdout.
//!
//! `text` (default) has no timestamp, because both the RouterOS log and `docker logs -t` add
//! their own. `LOG_FORMAT=json` switches to JSON lines with a `time` field.

use std::io::Write;
use std::sync::OnceLock;

use serde_json::Value;

use crate::util::{iso, now_ms};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
    Silent,
}

impl Level {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "info" => Self::Info,
            "warn" => Self::Warn,
            "error" => Self::Error,
            "fatal" => Self::Fatal,
            "silent" => Self::Silent,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Fatal | Self::Silent => "fatal",
        }
    }
}

static SETTINGS: OnceLock<(Level, bool)> = OnceLock::new();

/// Sets the minimum level and format. Nothing is logged before this call.
pub fn init(level: Level, json: bool) {
    let _ = SETTINGS.set((level, json));
}

pub fn enabled(level: Level) -> bool {
    SETTINGS.get().is_some_and(|(min, _)| level >= *min)
}

pub fn write(level: Level, message: &str, fields: &[(&str, Value)]) {
    let json = SETTINGS.get().is_some_and(|(_, json)| *json);
    let line = format_line(level, message, fields, json.then(now_ms));
    // A closed stdout must not stop the updater.
    let _ = std::io::stdout().lock().write_all(line.as_bytes());
}

fn format_line(
    level: Level,
    message: &str,
    fields: &[(&str, Value)],
    json_time: Option<i64>,
) -> String {
    if let Some(time) = json_time {
        let mut line = serde_json::Map::new();
        line.insert("time".into(), iso(time).into());
        line.insert("level".into(), level.name().into());
        line.insert("msg".into(), message.into());
        for (key, value) in fields {
            line.insert((*key).into(), value.clone());
        }
        return format!("{}\n", Value::Object(line));
    }

    let mut line = format!("{} {message}", level.name().to_uppercase());
    for (key, value) in fields {
        let plain = value.as_str().filter(|text| {
            !text.is_empty()
                && !text.contains(|c: char| c.is_whitespace() || c.is_control() || c == '"')
        });
        match plain {
            Some(text) => line.push_str(&format!(" {key}={text}")),
            // JSON quoting keeps remote text from forging extra log lines.
            None => line.push_str(&format!(" {key}={value}")),
        }
    }
    line.push('\n');
    line
}

/// `log!(Info, "message", key = value, ...)`
#[macro_export]
macro_rules! log {
    ($level:ident, $message:expr $(, $key:ident = $value:expr)* $(,)?) => {
        if $crate::log::enabled($crate::log::Level::$level) {
            $crate::log::write(
                $crate::log::Level::$level,
                $message,
                &[$((stringify!($key), ::serde_json::json!($value))),*],
            );
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_lines_quote_only_when_needed() {
        let fields = [("ip", json!("1.1.1.1")), ("error", json!("a\nb")), ("n", json!(3))];
        assert_eq!(
            format_line(Level::Info, "Hi", &fields, None),
            "INFO Hi ip=1.1.1.1 error=\"a\\nb\" n=3\n"
        );
    }

    #[test]
    fn json_lines_carry_time_and_level() {
        let line = format_line(Level::Warn, "Hi", &[("ip", json!("1.1.1.1"))], Some(0));
        let value: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            value,
            json!({"time": "1970-01-01T00:00:00.000Z", "level": "warn", "msg": "Hi", "ip": "1.1.1.1"})
        );
    }
}
