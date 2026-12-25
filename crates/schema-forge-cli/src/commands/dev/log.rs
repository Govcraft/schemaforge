//! Terminal output for `schemaforge dev`.

use console::{style, Style};

fn print(label: &str, color: Style, message: &str) {
    let time = chrono::Local::now().format("%H:%M:%S").to_string();
    let time = style(time).for_stderr().dim();
    if label.is_empty() {
        eprintln!("  {time}  {message}");
    } else {
        eprintln!("  {time}  {} {message}", color.for_stderr().apply_to(label));
    }
}

pub fn info(message: &str) {
    print("", Style::new(), message);
}

pub fn warning(message: &str) {
    print("warning:", Style::new().yellow().bold(), message);
}

pub fn error(message: &str) {
    let (first, rest) = message.split_once('\n').unwrap_or((message, ""));
    print("error:", Style::new().red().bold(), first);
    detail(rest);
}

/// A continuation of the entry above it.
pub fn detail(message: &str) {
    for line in message.lines() {
        eprintln!("            {line}");
    }
}

/// Lines a server prints that tell the person editing schemas nothing.
fn is_noise(line: &str) -> bool {
    line.trim().is_empty() || line.starts_with("Tracing ")
}

#[derive(Debug, PartialEq, Eq)]
enum Line {
    Info(String),
    Warning(String),
    Error(String),
    Detail(String),
    Hidden,
}

/// Interpret a line from `serve --format plain`: `error<TAB>...`,
/// `warning<TAB>...`, or a structured JSON log record.
fn classify(line: &str, verbose: bool) -> Line {
    if let Some(message) = line.strip_prefix("error\t") {
        return Line::Error(message.into());
    }
    if let Some(message) = line.strip_prefix("warning\t") {
        return Line::Warning(message.into());
    }
    let Ok(serde_json::Value::Object(record)) = serde_json::from_str(line) else {
        return if is_noise(line) && !verbose {
            Line::Hidden
        } else {
            Line::Detail(line.into())
        };
    };
    let text = |value: &serde_json::Value| match value {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let mut message = String::new();
    if let Some(fields) = record.get("fields").and_then(|fields| fields.as_object()) {
        message = fields.get("message").map(text).unwrap_or_default();
        for (name, value) in fields {
            if name != "message" && !name.starts_with("log.") {
                message.push_str(&format!(" {name}={}", text(value)));
            }
        }
    }
    match record.get("level").and_then(|level| level.as_str()) {
        Some("ERROR") => Line::Error(message),
        Some("WARN") => Line::Warning(message),
        _ if verbose => Line::Info(message),
        _ => Line::Hidden,
    }
}

pub fn server_line(line: &str, verbose: bool) {
    match classify(line, verbose) {
        Line::Info(message) => info(&message),
        Line::Warning(message) => warning(&message),
        Line::Error(message) => error(&message),
        Line::Detail(message) => detail(&message),
        Line::Hidden => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_output_is_reduced_to_what_matters() {
        let info = r#"{"level":"INFO","fields":{"message":"request","status":200}}"#;
        assert_eq!(classify(info, false), Line::Hidden);
        assert_eq!(
            classify(info, true),
            Line::Info("request status=200".into())
        );
        let warn = r#"{"level":"WARN","fields":{"message":"slow","log.target":"x"}}"#;
        assert_eq!(classify(warn, false), Line::Warning("slow".into()));
        assert_eq!(classify("error\tbad", false), Line::Error("bad".into()));
        assert_eq!(
            classify("  second line", false),
            Line::Detail("  second line".into())
        );
    }
}
