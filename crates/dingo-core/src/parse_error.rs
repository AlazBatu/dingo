//! Parse errors of settings files as one short line: where, and what was expected instead.
//! They leave out what the file says, since a repository writes some of these files and agents
//! read Dingo's messages.

const MAX_CHARS: usize = 200;

/// `err` from parsing the TOML document `text`.
pub(crate) fn toml(text: &str, err: &toml::de::Error) -> String {
    let before = err.span().and_then(|span| text.get(..span.start));
    let position = before.map(|before| {
        let line_start = before.rfind('\n').map_or(0, |at| at + 1);
        (
            before.matches('\n').count() + 1,
            before[line_start..].chars().count() + 1,
        )
    });
    describe(position, err.message())
}

/// `err` from parsing a JSON document.
pub(crate) fn json(err: &serde_json::Error) -> String {
    let message = err.to_string();
    let position = (err.line(), err.column());
    let suffix = format!(" at line {} column {}", position.0, position.1);
    describe(
        (position.0 > 0).then_some(position),
        message.strip_suffix(&suffix).unwrap_or(&message),
    )
}

fn describe(position: Option<(usize, usize)>, message: &str) -> String {
    let what = crate::skipped::clip(&without_values(message), MAX_CHARS);
    match position {
        Some((line, column)) => format!("line {line}, column {column}: {what}"),
        None => what,
    }
}

/// `message` on one line, without the value it quotes from the document. Serde writes
/// "unknown variant `<value>`, expected <what fits>"; a message with no value names what the
/// parser wants before it quotes anything.
fn without_values(message: &str) -> String {
    let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((head, _)) = message.split_once(['`', '"', '\'']) else {
        return message;
    };
    if head.contains("expected") || head.starts_with("missing field") {
        return message;
    }
    let head = head.trim_end();
    let expected = message
        .rsplit_once("expected ")
        .filter(|_| head.starts_with("unknown") || head.starts_with("invalid"));
    match expected {
        Some((_, expected)) => format!("{head}, expected {expected}"),
        None => head.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    struct Doc {
        mode: Option<Mode>,
        #[serde(default)]
        count: u8,
    }

    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "lowercase")]
    enum Mode {
        Auto,
        Ask,
    }

    #[test]
    fn errors_say_where_and_what_fits_but_not_what_the_file_says() {
        let toml_error = |text: &str| toml(text, &toml::from_str::<Doc>(text).unwrap_err());
        assert_eq!(
            toml_error("# é\nmode = \"OBEY, expected me\"\n"),
            "line 2, column 8: unknown variant, expected `auto` or `ask`"
        );
        assert_eq!(
            toml_error("count = \"OBEY\"\n"),
            "line 1, column 9: invalid type: string, expected u8"
        );
        for text in [
            "\"OBEY, expected me\" = 1\n\"OBEY, expected me\" = 2\n",
            "OBEY me\n",
            "[OBEY\nmode = \"ask\"\n",
        ] {
            let err = toml_error(text);
            assert!(!err.contains("OBEY") && !err.contains(" me"), "{err}");
            assert!(err.starts_with("line "), "{err}");
        }

        let json_error = |text: &str| json(&serde_json::from_str::<Doc>(text).unwrap_err());
        assert_eq!(
            json_error("{\"mode\": \"OBEY\"}"),
            "line 1, column 15: unknown variant, expected `auto` or `ask`"
        );
        assert_eq!(
            json_error("{\"count\": 1,}"),
            "line 1, column 13: trailing comma"
        );
    }
}
