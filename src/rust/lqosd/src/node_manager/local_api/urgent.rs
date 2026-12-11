use serde::Serialize;

use crate::urgent;

// Remove ANSI escape sequences (basic CSI/OSC handling) for browser display
// while preserving multi-byte UTF-8 text verbatim.
fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut text_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1B {
            out.push_str(&input[text_start..i]);
            i += 1;
            if i >= bytes.len() {
                text_start = i;
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ ... final byte 0x40..=0x7E
                    i += 1;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7E).contains(&b) {
                            break;
                        }
                    }
                }
                b']' => {
                    // OSC: ESC ] ... BEL (0x07) or ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Other ESC sequence: skip at least the following byte/codepoint.
                    i += 1;
                }
            }
            while i < bytes.len() && !input.is_char_boundary(i) {
                i += 1;
            }
            text_start = i;
        } else {
            i += 1;
        }
    }
    if text_start < bytes.len() {
        out.push_str(&input[text_start..]);
    }
    out
}

#[derive(Debug, Serialize)]
pub struct UrgentStatus {
    pub has_urgent: bool,
    pub count: usize,
}

#[derive(Debug, Serialize)]
pub struct UrgentItem {
    pub id: u64,
    pub ts: u64,
    pub source: String,
    pub severity: String,
    pub code: String,
    pub message: String,
    pub context: Option<String>,
    pub clearable: bool,
}

#[derive(Debug, Serialize)]
pub struct UrgentList {
    pub items: Vec<UrgentItem>,
}

fn merged_urgent_items() -> Vec<UrgentItem> {
    let mut items: Vec<UrgentItem> = urgent::list()
        .into_iter()
        .map(|i| UrgentItem {
            id: i.id,
            ts: i.ts,
            source: format!("{:?}", i.source),
            severity: format!("{:?}", i.severity),
            code: i.code,
            message: strip_ansi(&i.message),
            context: i.context,
            clearable: true,
        })
        .collect();
    items.sort_by_key(|item| item.ts);
    items.reverse();
    items
}

pub fn urgent_status_data() -> UrgentStatus {
    let items = merged_urgent_items();
    UrgentStatus {
        has_urgent: !items.is_empty(),
        count: items.len(),
    }
}

pub fn urgent_list_data() -> UrgentList {
    UrgentList {
        items: merged_urgent_items(),
    }
}

pub fn urgent_clear_id(id: u64) -> bool {
    urgent::clear(id)
}

pub fn urgent_clear_all_data() {
    urgent::clear_all();
}

#[cfg(test)]
mod tests {
    use super::strip_ansi;

    #[test]
    fn strip_ansi_preserves_multibyte_utf8_without_mojibake() {
        let raw = "Topology paused — retrying \u{2014} café — \x1b[31merror\x1b[0m \x1b]0;title\x07ok";
        assert_eq!(strip_ansi(raw), "Topology paused — retrying — café — error ok");
    }

    #[test]
    fn strip_ansi_handles_osc_st_and_trailing_esc() {
        let raw = "a\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\b\x1b";
        assert_eq!(strip_ansi(raw), "alinkb");
    }
}
