//! Frontend-agnostic resume hint. Frontends own styling and rendering.

/// Build a shell-quoted return command for the session and selected thread.
///
/// Returns plain text for the caller to style and print.
pub fn format_resume_hint(session_id: &str, thread: Option<aj_session::ThreadId>) -> String {
    let quoted = format!("'{}'", session_id.replace('\'', "'\\''"));
    let target = thread
        .map(|id| format!(" --thread {id}"))
        .unwrap_or_default();
    format!("Session: {session_id} (resume with: aj continue {quoted}{target})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_hint_quotes_opaque_session_ids() {
        let session = "a'b $(echo injected)";
        let thread = aj_session::ThreadId::from_u128(42);
        let hint = format_resume_hint(session, Some(thread));
        let command = hint
            .split_once(" (resume with: ")
            .unwrap()
            .1
            .strip_suffix(')')
            .unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("aj() {{ printf '%s\\000' \"$@\"; }}; {command}"))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            output.stdout,
            format!("continue\0{session}\0--thread\0{thread}\0").into_bytes()
        );
        assert_eq!(
            format_resume_hint("abc", None),
            "Session: abc (resume with: aj continue 'abc')"
        );
    }

    #[test]
    fn format_resume_hint_round_trips_session_id() {
        let thread = aj_session::ThreadId::from_u128(7);
        let hint = format_resume_hint("abc123", Some(thread));
        assert_eq!(
            hint,
            format!("Session: abc123 (resume with: aj continue 'abc123' --thread {thread})")
        );
    }
}
