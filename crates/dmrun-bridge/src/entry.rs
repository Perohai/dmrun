use super::{json, le_u16, notify, BridgeOut};

#[derive(Default)]
pub(super) struct Entry {
    entered: bool,
    notice: Option<String>,
}

impl Entry {
    pub(super) fn entered(&self) -> bool {
        self.entered
    }

    /// Stock type 182 carries one NUL-terminated login message. It is not a
    /// verdict by itself. Keep at most one bounded string until QUIT or entry.
    pub(super) fn notice(&mut self, body: &[u8]) {
        if self.entered {
            return;
        }
        self.notice = None;
        let Some(bytes) = body.strip_suffix(&[0]) else { return };
        if bytes.len() > 16_384 || bytes.contains(&0) {
            return;
        }
        let text = String::from_utf8_lossy(bytes);
        let text = text.trim();
        if !text.is_empty() {
            self.notice = Some(text.to_owned());
        }
    }

    /// A self-mob assignment confirms world entry, once per upstream socket.
    pub(super) fn enter(&mut self, out: &BridgeOut) -> bool {
        if self.entered {
            return false;
        }
        self.entered = true;
        self.notice = None;
        let _ = out.send(json!({"t":"bridge_entered"}).to_string());
        true
    }

    pub(super) fn quit(&self, body: &[u8], is_guest: bool, out: &BridgeOut) -> serde_json::Value {
        if !self.entered && body == [10, 0] {
            let mut denial = json!({"t":"denied","reason":"world_ban"});
            if let Some(message) = &self.notice {
                denial["message"] = json!(message);
            }
            denial
        } else {
            let reason = le_u16(body).unwrap_or(0);
            let message = if let Some(notice) = &self.notice {
                notice.clone()
            } else if is_guest && reason == 0 {
                "The upstream BYOND server ended the session (reason 0). Many public servers disallow Guest accounts — sign in with a BYOND account and try again.".to_owned()
            } else {
                format!("The upstream BYOND server ended the session (reason {reason}).")
            };
            notify(out, &format!("the native upstream ended the session (reason {reason})"));
            json!({
                "t": "denied",
                "reason": "upstream_closed",
                "message": message,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::mpsc::channel;

    #[test]
    fn stock_banned_quit_delivers_login_notice_as_text() {
        let (tx, rx) = channel();
        let out = BridgeOut::from_channel(tx);
        let mut entry = Entry::default();
        entry.notice("Banned by host: <img onerror='x'> 房间已关闭。\n\0".as_bytes());
        assert!(rx.try_recv().is_err());
        let msg = entry.quit(&[10, 0], false, &out);
        assert_eq!(msg, json!({"t":"denied","reason":"world_ban",
            "message":"Banned by host: <img onerror='x'> 房间已关闭。"}));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn bare_or_malformed_notice_uses_generic_world_denial() {
        let (tx, rx) = channel();
        let out = BridgeOut::from_channel(tx);
        let oversized = [vec![b'a'; 16_385], vec![0]].concat();
        for body in [None, Some(&b"\n\0"[..]), Some(b"missing terminator"),
            Some(b"first\0tail\0"), Some(oversized.as_slice())] {
            let mut entry = Entry::default();
            if let Some(body) = body {
                entry.notice(b"earlier\0");
                entry.notice(body);
            }
            let msg = entry.quit(&[10, 0], false, &out);
            assert_eq!(msg, json!({"t":"denied","reason":"world_ban"}));
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn other_quit_and_in_world_disconnect_emit_terminal_upstream_closed_denial() {
        let (tx, rx) = channel();
        let out = BridgeOut::from_channel(tx);
        let mut entry = Entry::default();
        entry.notice(b"login notice\0");
        for quit in [&[6, 0][..], &[10], &[10, 0, 0]] {
            let denial = entry.quit(quit, false, &out);
            assert_eq!(serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap()["t"], "msg");
            assert_eq!(denial["t"], "denied");
            assert_eq!(denial["reason"], "upstream_closed");
            assert_eq!(denial["message"], "login notice");
        }
        let mut entry = Entry::default();
        assert!(entry.enter(&out));
        assert_eq!(rx.try_recv().unwrap(), r#"{"t":"bridge_entered"}"#);
        assert!(!entry.enter(&out));
        entry.notice(b"late notice\0");
        let denial = entry.quit(&[0, 0], true, &out);
        assert_eq!(serde_json::from_str::<Value>(&rx.try_recv().unwrap()).unwrap()["t"], "msg");
        assert_eq!(denial["t"], "denied");
        assert_eq!(denial["reason"], "upstream_closed");
        assert!(denial["message"].as_str().unwrap().contains("Guest"));
        assert!(rx.try_recv().is_err());
    }
}
