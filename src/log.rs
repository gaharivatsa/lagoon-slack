//! Log lines on standard error (standard output is the MCP connection, or a command's answer). With
//! SLACK_MCP_LOG_FORMAT=json each line is one JSON object, `{"time", "level", "message", ...fields}`, the shape lagoon's
//! host reads from the watch: the level in lower case (`info`, `error`) and the words in `message`, an `error` field
//! beside them when there is one. Otherwise a line of words: `INFO Watching Slack… me=U1`.

use std::fmt::Debug;

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

/// The line format.
pub struct Lines {
    pub json: bool,
}

#[derive(Default)]
struct Fields {
    message: String,
    rest: Vec<(String, Value)>,
}

impl Fields {
    fn put(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = match value {
                Value::String(s) => s,
                other => other.to_string(),
            };
        } else {
            self.rest.push((field.name().to_string(), value));
        }
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.put(field, Value::String(format!("{value:?}")));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, Value::String(value.to_string()));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, Value::from(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, Value::from(value));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field, Value::from(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, Value::from(value));
    }
}

impl<S, N> FormatEvent<S, N> for Lines
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, _ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> std::fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let level = event.metadata().level().as_str();
        if self.json {
            writeln!(writer, "{}", Value::Object(line(level, fields)))
        } else {
            write!(writer, "{level} {}", fields.message)?;
            for (k, v) in fields.rest {
                match v {
                    Value::String(s) => write!(writer, " {k}={s}")?,
                    other => write!(writer, " {k}={other}")?,
                }
            }
            writeln!(writer)
        }
    }
}

fn line(level: &str, fields: Fields) -> Map<String, Value> {
    let mut o = Map::new();
    o.insert("time".into(), Value::String(jiff::Timestamp::now().to_string()));
    o.insert("level".into(), Value::String(level.to_lowercase()));
    o.insert("message".into(), Value::String(fields.message));
    for (k, v) in fields.rest {
        o.insert(k, v);
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_json_line_has_the_level_in_lower_case_and_the_words_in_message() {
        let fields = Fields { message: "poll: Slack answered ratelimited".into(), rest: vec![("error".into(), Value::String("x".into()))] };
        let o = line("ERROR", fields);
        assert_eq!(o["level"], "error");
        assert_eq!(o["message"], "poll: Slack answered ratelimited");
        assert_eq!(o["error"], "x");
    }
}
