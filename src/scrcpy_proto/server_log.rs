struct Entry<'a> {
    raw: &'a str,
    pid: u32,
    server_tag: bool,
    message: &'a str,
}

// logcat -v brief pads short tags and PIDs with spaces: E/scrcpy  (  123): ...
fn parse(raw: &str) -> Option<Entry<'_>> {
    let (_, rest) = raw.split_once('/')?;
    let (tag, rest) = rest.split_once('(')?;
    let server_tag = match tag.trim_end() {
        "scrcpy" => true,
        "AndroidRuntime" => false,
        _ => return None,
    };
    let (pid, message) = rest.split_once("):")?;
    Some(Entry {
        raw,
        pid: pid.trim().parse().ok()?,
        server_tag,
        message: message.trim(),
    })
}

pub(super) fn failure_lines(out: &str) -> Vec<String> {
    let entries: Vec<_> = out.lines().filter_map(parse).collect();
    // AndroidRuntime often mentions scrcpy only in a frame *after* the exception.
    let Some(server) = entries.iter().rfind(|e| {
        e.server_tag
            || e.message.contains("com.genymobile.scrcpy.")
            || e.message.contains("Lcom/genymobile/scrcpy/")
    }) else {
        return Vec::new();
    };

    let (mut headline, mut exception, mut cause, mut frame) = (None, None, None, None);
    for entry in entries.iter().filter(|e| e.pid == server.pid) {
        let msg = entry.message;
        if msg.starts_with("Caused by:") {
            cause = Some(entry.raw); // Keep the deepest cause, even after a long stack.
        } else if msg.starts_with("at ") {
            if msg.starts_with("at com.genymobile.scrcpy.") && frame.is_none() {
                frame = Some(entry.raw);
            }
        } else if msg.starts_with("FATAL EXCEPTION") {
            headline = Some(entry.raw);
            exception = None;
            cause = None;
            frame = None;
        } else if msg.split([':', ' ']).next().is_some_and(|name| {
            name.ends_with("Exception") || name.ends_with("Error") || name.ends_with("Throwable")
        }) {
            exception = Some(entry.raw);
        } else if entry.server_tag && !msg.starts_with("... ") && !msg.is_empty() {
            headline = Some(entry.raw);
        }
    }
    let mut selected = [headline, exception, cause, frame];
    // A server may report a startup error directly, without a Java exception.
    if exception.is_none() && cause.is_none() && frame.is_none() {
        let messages = entries
            .iter()
            .rev()
            .filter(|e| e.pid == server.pid && e.server_tag);
        for (slot, entry) in selected.iter_mut().zip(messages) {
            *slot = Some(entry.raw);
        }
    }
    selected
        .into_iter()
        .flatten()
        .map(|line| line.chars().take(200).collect())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_exception_and_deepest_cause_across_interleaved_processes() {
        let log = "E/AndroidRuntime(  87): FATAL EXCEPTION: main\n\
                   E/AndroidRuntime(  87): java.lang.RuntimeException: startup failed\n\
                   E/AndroidRuntime(  88): java.lang.IllegalStateException: unrelated\n\
                   E/AndroidRuntime(  87): \tat com.genymobile.scrcpy.Server.main(Server.java:1)\n\
                   E/AndroidRuntime(  87): Caused by: java.io.IOException: wrapper\n\
                   E/AndroidRuntime(  87): Caused by: android.system.ErrnoException: denied\n\
                   E/AndroidRuntime(  87): \tat com.genymobile.scrcpy.Other.run(Other.java:2)\n\
                   E/AndroidRuntime(  88): Caused by: java.lang.Error: unrelated";
        let lines = failure_lines(log);
        assert_eq!(lines.len(), 4);
        assert!(lines[1].contains("RuntimeException: startup failed"));
        assert!(lines[2].contains("Caused by: android.system.ErrnoException: denied"));
        assert!(lines[3].contains("scrcpy.Server.main"));
        assert!(lines.iter().all(|s| s.contains("(  87)")));
    }

    #[test]
    fn latest_server_tag_selects_the_pid_and_bounds_unicode_output() {
        let log = format!(
            "E/scrcpy  (  999): old server\n\
             W/scrcpy  (12345): {}\n\
             E/AndroidRuntime(12345): java.lang.LinkageError: missing class\n\
             E/AndroidRuntime(  999): java.lang.Error: unrelated",
            "错误".repeat(150)
        );
        let lines = failure_lines(&log);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].chars().count(), 200);
        assert!(lines[1].contains("LinkageError"));
    }

    #[test]
    fn class_loading_failure_needs_no_stack_frame() {
        let log =
            "E/AndroidRuntime(112): java.lang.ClassNotFoundException: com.genymobile.scrcpy.Server";
        assert_eq!(failure_lines(log), [log]);
    }

    #[test]
    fn direct_server_messages_keep_only_four_recent_lines_from_one_pid() {
        let log = "W/scrcpy  ( 87): first\nW/scrcpy  ( 87): second\nW/scrcpy  ( 87): third\n\
                   W/scrcpy  ( 42): other\nW/scrcpy  ( 87): fourth\nE/scrcpy  ( 87): failed";
        let lines = failure_lines(log);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].ends_with("failed"));
        assert!(lines[3].ends_with("second"));
        assert!(lines.iter().all(|s| s.contains("( 87)")));
    }

    #[test]
    fn skips_unrelated_or_unattributed_runtime_errors() {
        let log = "--------- beginning of crash\n\
                   E/AndroidRuntime( 42): java.lang.Exception: scrcpy not installed\n\
                   E/scrcpy  (bad): unknown PID\n\
                   E/Other   ( 42): at com.genymobile.scrcpy.Server.main";
        assert!(failure_lines(log).is_empty());
    }
}
