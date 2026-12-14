//! Keep a replay from answering an old device query into today's shell.
//! Live output is untouched. Cancel the triggering byte, even when the
//! emulator already received the prefix before it disconnected. Never
//! buffer output across reads: each read has its own resume cursor.
//!
//! This covers common 7-bit VT queries and side effects, not arbitrary
//! control protocols. Clients must also gate input while replaying.
#[derive(Default, Clone, Copy)]
enum State {
    #[default]
    Text,
    Esc,
    Csi,
    Osc,
    String,
    Skip,
    SkipEsc,
}

#[derive(Default)]
pub(super) struct ReplayFilter {
    state: State,
    prefix: [u8; 16],
    len: usize,
}

const CAN: u8 = 0x18;
const ESC: u8 = 0x1b;

impl ReplayFilter {
    pub(super) fn filter(&mut self, data: &[u8]) -> Box<[u8]> {
        use State::*;
        let mut out = Vec::with_capacity(data.len());
        let mut input = data;
        while let Some((&head, rest)) = input.split_first() {
            let mut byte = head;
            if matches!(self.state, Text) && byte != ESC {
                // Bypass the state machine for plain text (including UTF-8).
                let n = input.iter().position(|&c| c == ESC).unwrap_or(input.len());
                out.extend_from_slice(&input[..n]);
                input = &input[n..];
                continue;
            }
            input = rest;
            let prefix = &self.prefix[..self.len];
            self.state = match (self.state, byte) {
                (_, CAN | 0x1a) => Text,
                (Skip | SkipEsc, ESC) => {
                    self.state = SkipEsc;
                    continue;
                }
                (SkipEsc, b'\\') | (Skip | SkipEsc, 7) => {
                    byte = CAN;
                    Text
                }
                (Skip | SkipEsc, _) => continue,
                (_, ESC) => {
                    self.len = 0;
                    Esc
                }
                (Esc, b'[') => Csi,
                (Esc, b']') => Osc,
                (Esc, b'P' | b'_') => String,
                (Esc, b'Z') => {
                    byte = CAN;
                    Text
                }
                (Csi, 0x40..=0x7e) => {
                    if query(prefix, byte) {
                        byte = CAN;
                    }
                    Text
                }
                (Osc, 7) => Text,
                // Clipboard, notifications and application-specific actions.
                (Osc, b';') if matches!(prefix, b"52" | b"9" | b"777" | b"1337") => {
                    byte = CAN;
                    Skip
                }
                (Osc, b'?')
                    if prefix.contains(&b';')
                        && matches!(
                            prefix.split(|c| *c == b';').next(),
                            Some(
                                b"4" | b"5"
                                    | b"10"
                                    | b"11"
                                    | b"12"
                                    | b"13"
                                    | b"14"
                                    | b"15"
                                    | b"16"
                                    | b"17"
                                    | b"18"
                                    | b"19"
                            )
                        ) =>
                {
                    byte = CAN;
                    Skip
                }
                (String, b'q') if matches!(prefix, b"+" | b"$") => {
                    byte = CAN;
                    Skip
                }
                (String, b'G') if prefix.is_empty() => {
                    byte = CAN;
                    Skip
                }
                (Csi | Osc | String, _) => {
                    if self.len < self.prefix.len() {
                        self.prefix[self.len] = byte;
                        self.len += 1;
                    }
                    self.state
                }
                _ => Text,
            };
            out.push(byte);
        }
        out.into_boxed_slice()
    }
}

fn query(params: &[u8], final_byte: u8) -> bool {
    match final_byte {
        b'c' | b'n' | b'x' => true, // device attributes, status, terminal parameters
        b'p' => params.ends_with(b"$"),
        b'q' => params.starts_with(b">"),
        b'S' | b'u' => params.starts_with(b"?"),
        b'y' => params.ends_with(b"*"),
        b't' => matches!(
            params.split(|c| *c == b';').next(),
            Some(b"11" | b"13" | b"14" | b"15" | b"16" | b"18" | b"19" | b"20" | b"21")
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_canceled_across_pty_reads_without_delaying_display_bytes() {
        for seq in [
            b"\x1b[6n".as_slice(),
            b"\x1b[?6n",
            b"\x1b[>c",
            b"\x1b[?2026$p",
            b"\x1b[?u",
            b"\x1b[>0q",
            b"\x1b[18t",
            b"\x1bZ",
        ] {
            let (last, prefix) = seq.split_last().unwrap();
            let mut filter = ReplayFilter::default();
            assert_eq!(&*filter.filter(prefix), prefix);
            assert_eq!(&*filter.filter(&[*last]), &[CAN]);
        }
    }

    #[test]
    fn text_styles_links_and_modes_survive_arbitrary_splits() {
        let bytes = "汉字\x1b[?1049h\x1b[1;38;5;25m\x1b[?2004h\x1b[2 q\x1b]8;;https://example.org/?a\x1b\\link\x1b]8;;\x07".as_bytes();
        let mut filter = ReplayFilter::default();
        for byte in bytes.chunks(1) {
            assert_eq!(&*filter.filter(byte), byte);
        }
    }

    #[test]
    fn do_not_reissue_clipboard_notifications_or_color_queries() {
        for action in [
            b"\x1b]52;c;data\x07".as_slice(),
            b"\x1b]9;msg\x1b\\",
            b"\x1b]11;?\x07",
            b"\x1bP+q544e\x1b\\",
            b"\x1bP$qm\x1b\\",
        ] {
            for split in 0..=action.len() {
                let mut filter = ReplayFilter::default();
                let first = filter.filter(&action[..split]);
                let second = filter.filter(&action[split..]);
                let bytes = [first.as_ref(), second.as_ref()].concat();
                assert!(bytes.contains(&CAN));
                assert!(!bytes.contains(&b'?'));
                assert_eq!(&*filter.filter(b"visible"), b"visible");
            }
        }
    }
}
