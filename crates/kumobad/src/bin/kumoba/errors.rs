use crate::client::Failure;
use serde::Deserialize;
use std::sync::LazyLock;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub code: String,
    pub reason: Option<String>,
    pub meaning: String,
    pub next: String,
    pub without_id: Option<String>,
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const ERRORS_JSON: &str = include_str!("../../../cli-spec/errors.json");

static TABLE: LazyLock<Vec<Entry>> =
    LazyLock::new(|| serde_json::from_str(ERRORS_JSON).expect("cli-spec/errors.json"));

pub fn table() -> &'static [Entry] {
    &TABLE
}

#[derive(Default)]
pub struct Context {
    pub command: Option<String>,
    pub id: Option<String>,
    pub id_from_env: bool,
    pub token_source: Option<String>,
}

fn lookup(code: &str, reason: Option<&str>) -> Option<&'static Entry> {
    table()
        .iter()
        .find(|entry| {
            entry.code == code && entry.reason.is_some() && entry.reason.as_deref() == reason
        })
        .or_else(|| {
            table()
                .iter()
                .find(|entry| entry.code == code && entry.reason.is_none())
        })
}

pub fn hint(failure: &Failure, context: &Context) -> Option<String> {
    let entry = lookup(&failure.code, failure.reason.as_deref())?;
    let id = context.id.as_deref().filter(|id| crate::args::plain(id));
    let template = match (id, entry.without_id.as_deref()) {
        (None, Some(without_id)) => without_id,
        _ => entry.next.as_str(),
    };
    let next = match context.command.as_deref() {
        Some(command) => template.replace("<command>", command),
        None if template.contains("<command>") => "`kumoba help` lists commands".to_string(),
        None => template.to_string(),
    };
    let retry = failure.retry_after.map_or_else(
        || "shortly".to_string(),
        |seconds| format!("in {seconds} s"),
    );
    let next = next
        .replace("<retry>", &retry)
        .replace("<version>", VERSION)
        .replace(
            "<token>",
            context
                .token_source
                .as_deref()
                .unwrap_or("KUMOBA_TOKEN, KUMOBA_TOKEN_FILE or $KUMOBA_HOME/token"),
        );
    let next = match id {
        Some(id) if context.id_from_env && failure.code == "not_found" => format!(
            "KUMOBA_SANDBOX={id} is not a sandbox on this daemon; unset it, or set it to one `kumoba list` shows"
        ),
        Some(id) => next.replace("<id>", id),
        None => next,
    };
    Some(match &failure.suggestion {
        Some(suggestion) => format!("{suggestion} {next}"),
        None => next,
    })
}

const LINE_LIMIT: usize = 1000;

fn printable(line: &str) -> String {
    let clean: String = line
        .chars()
        .map(|each| if each.is_control() { ' ' } else { each })
        .collect();
    match clean.char_indices().nth(LINE_LIMIT) {
        Some((end, _)) => format!("{}...", &clean[..end]),
        None => clean,
    }
}

pub fn plain(failure: &Failure, hint: Option<&str>) -> String {
    let message = failure
        .message
        .split('\n')
        .map(printable)
        .collect::<Vec<_>>();
    let mut lines = message.iter().map(String::as_str);
    let mut text = format!(
        "kumoba: {} [{}]\n",
        lines.next().unwrap_or_default(),
        failure.code
    );
    for line in lines {
        if !line.is_empty() {
            text.push_str("  ");
        }
        text.push_str(line);
        text.push('\n');
    }
    if let Some(hint) = hint {
        let _ = std::fmt::Write::write_fmt(&mut text, format_args!("hint: {}\n", printable(hint)));
    }
    text
}

pub fn json(failure: &Failure, hint: Option<&str>) -> String {
    let quote = |text: &str| serde_json::to_string(text).expect("json string");
    let mut fields = vec![format!("\"code\":{}", quote(&failure.code))];
    if let Some(reason) = &failure.reason {
        fields.push(format!("\"reason\":{}", quote(reason)));
    }
    fields.push(format!("\"message\":{}", quote(&failure.message)));
    if let Some(hint) = hint {
        fields.push(format!("\"hint\":{}", quote(hint)));
    }
    if let Some(status) = failure.status {
        fields.push(format!("\"status\":{status}"));
    }
    format!("{{\"error\":{{{}}}}}\n", fields.join(","))
}

pub fn help() -> String {
    let mut text = String::from(
        "Errors\n\n\
On failure kumoba prints `kumoba: <message> [<code>]` on stderr, then `hint: <next step>`.\n\
With --json anywhere before --, it prints one JSON object on stderr instead:\n  \
{\"error\":{\"code\":\"...\",\"reason\":\"...\",\"message\":\"...\",\"hint\":\"...\",\"status\":404}}\n\
reason is set when one code covers several cases, and status when kumobad answered.\n\
A message of several lines, such as a boot failure quoting a log, keeps [<code>] on its\n\
first line and indents the rest by two spaces.\n\n",
    );
    for entry in table() {
        let name = match entry.reason.as_deref() {
            Some(reason) => format!("{} ({reason})", entry.code),
            None => entry.code.clone(),
        };
        let next = entry
            .next
            .replace("<retry>", "after the Retry-After seconds")
            .replace("<version>", "this CLI's version")
            .replace(
                "<token>",
                "KUMOBA_TOKEN, KUMOBA_TOKEN_FILE or $KUMOBA_HOME/token",
            );
        let _ = std::fmt::Write::write_fmt(
            &mut text,
            format_args!("  {name}\n      {}\n      Next: {next}.\n", entry.meaning),
        );
    }
    text
}
