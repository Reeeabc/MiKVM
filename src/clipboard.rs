mod win32;

pub use win32::{clipboard_sequence, read_pc_clipboard_text, write_pc_clipboard_text};

/// Pure PC <-> TV clipboard loopback debounce & sequence-change tracker.
#[derive(Debug, Default)]
pub struct ClipboardSyncGuard {
    last_pc_seq: u32,
    last_synced_text: String,
}

impl ClipboardSyncGuard {
    pub fn new(initial_seq: u32) -> Self {
        Self {
            last_pc_seq: initial_seq,
            last_synced_text: String::new(),
        }
    }

    /// Returns new PC clipboard text to push to TV when `enabled`, `current_seq != last_pc_seq`,
    /// and the text differs from the last synced payload. Never calls `read_pc` when disabled or
    /// when the clipboard sequence number has not changed.
    pub fn take_pc_to_tv(
        &mut self,
        enabled: bool,
        current_seq: u32,
        read_pc: impl FnOnce() -> Option<String>,
    ) -> Option<String> {
        if !enabled || current_seq == self.last_pc_seq {
            return None;
        }
        self.last_pc_seq = current_seq;
        let text = read_pc()?;
        if text.is_empty() || text == self.last_synced_text {
            return None;
        }
        self.last_synced_text = text.clone();
        Some(text)
    }

    /// Writes an incoming TV clipboard update to PC unless disabled, empty, or an echo of the last
    /// synced payload. Only advances state when `write_pc` returns the new clipboard sequence.
    pub fn apply_tv_to_pc(
        &mut self,
        enabled: bool,
        text: &str,
        write_pc: impl FnOnce(&str) -> Option<u32>,
    ) -> bool {
        if !enabled || text.is_empty() || text == self.last_synced_text {
            return false;
        }
        if let Some(new_seq) = write_pc(text) {
            self.last_pc_seq = new_seq;
            self.last_synced_text = text.to_string();
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::win32::{decode_unicode_clipboard_slice, ClipboardPrivacyFlags};
    use super::*;

    #[test]
    fn privacy_flags_block_monitor_exclusion_and_history_zero_only() {
        // Ordinary clipboard with no privacy markers is allowed
        assert!(!ClipboardPrivacyFlags {
            exclude_monitor_present: false,
            can_include_in_history: None,
        }
        .is_sensitive());

        // CanIncludeInClipboardHistory = 1 (explicitly allowed) is NOT sensitive
        assert!(!ClipboardPrivacyFlags {
            exclude_monitor_present: false,
            can_include_in_history: Some(1),
        }
        .is_sensitive());

        // CanIncludeInClipboardHistory = 0 (blocked) IS sensitive
        assert!(ClipboardPrivacyFlags {
            exclude_monitor_present: false,
            can_include_in_history: Some(0),
        }
        .is_sensitive());

        // ExcludeClipboardContentFromMonitorProcessing presence ALWAYS marks sensitive,
        // even if CanIncludeInClipboardHistory is absent or non-zero
        assert!(ClipboardPrivacyFlags {
            exclude_monitor_present: true,
            can_include_in_history: None,
        }
        .is_sensitive());
        assert!(ClipboardPrivacyFlags {
            exclude_monitor_present: true,
            can_include_in_history: Some(1),
        }
        .is_sensitive());
    }

    #[test]
    fn unicode_clipboard_slice_decoding_handles_nul_empty_and_utf16() {
        assert_eq!(decode_unicode_clipboard_slice(&[]), None);
        assert_eq!(decode_unicode_clipboard_slice(&[0]), None);
        let mut wide: Vec<u16> = "你好 MiKVM".encode_utf16().collect();
        wide.push(0);
        wide.extend("TRAILING_GARBAGE".encode_utf16());
        assert_eq!(
            decode_unicode_clipboard_slice(&wide).as_deref(),
            Some("你好 MiKVM")
        );
    }

    #[test]
    fn clipboard_sync_guard_prevents_pc_tv_loopback_and_skips_unchanged_sequence() {
        let mut guard = ClipboardSyncGuard::new(10);

        // 1. Same sequence number never even invokes PC clipboard reader
        assert_eq!(
            guard.take_pc_to_tv(true, 10, || panic!("must not open clipboard when seq unchanged")),
            None
        );

        // 2. Disabled sync neither reads PC nor consumes sequence change
        assert_eq!(
            guard.take_pc_to_tv(false, 11, || panic!("must not read when disabled")),
            None
        );
        assert_eq!(
            guard.take_pc_to_tv(true, 11, || Some("hello-tv".to_string())),
            Some("hello-tv".to_string())
        );

        // 3. Immediate TV echo of "hello-tv" is suppressed (zero loopback to PC)
        assert!(!guard.apply_tv_to_pc(true, "hello-tv", |_| {
            panic!("must not echo same payload back to PC")
        }));

        // 4. Fresh TV copy writes to PC and advances PC sequence to 12
        assert!(guard.apply_tv_to_pc(true, "from-tv", |t| {
            assert_eq!(t, "from-tv");
            Some(12)
        }));
        // Re-entering TV at seq 12 skips reading PC; even if another app bumps seq to 13 with same text,
        // text dedup still prevents echoing "from-tv" back to TV!
        assert_eq!(
            guard.take_pc_to_tv(true, 12, || panic!("must not read at seq written by self")),
            None
        );
        assert_eq!(
            guard.take_pc_to_tv(true, 13, || Some("from-tv".to_string())),
            None
        );

        // 5. Sensitive PC clipboard returns None: advances seq to 14 so we don't re-read repeatedly,
        //    while preserving last_synced_text ("from-tv")
        assert_eq!(guard.take_pc_to_tv(true, 14, || None), None);
        assert_eq!(
            guard.take_pc_to_tv(true, 14, || panic!("already checked seq 14")),
            None
        );

        // 6. Transient PC write failure does NOT poison last_synced_text, allowing retry
        assert!(!guard.apply_tv_to_pc(true, "retry-me", |_| None));
        assert!(guard.apply_tv_to_pc(true, "retry-me", |_| Some(15)));

        // 7. Empty / disabled TV payloads are ignored
        assert!(!guard.apply_tv_to_pc(true, "", |_| panic!("empty must be ignored")));
        assert!(!guard.apply_tv_to_pc(false, "ignored", |_| panic!("disabled must be ignored")));
    }
}
