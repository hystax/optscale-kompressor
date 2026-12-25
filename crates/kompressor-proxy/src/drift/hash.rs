//! The hashes and sizes the comparison is made of.

use serde_json::Value;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// FNV-1a, for the reason the prefix tracker uses it: no per-process seed, so
/// a value means the same thing after a restart.
#[derive(Clone, Copy)]
pub(super) struct Fnv(pub(super) u64);

impl Fnv {
    pub(super) fn new() -> Fnv {
        Fnv(FNV_OFFSET)
    }

    pub(super) fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(FNV_PRIME);
        }
    }

    /// One structural byte, so `["ab"]` and `["a","b"]` hash apart.
    pub(super) fn mark(&mut self, tag: u8) {
        self.bytes(&[0xff, tag]);
    }

    pub(super) fn word(&mut self, word: u64) {
        self.bytes(&word.to_le_bytes());
    }
}

/// Hash `value` in document order, skipping `cache_control` markers.
///
/// `opaque` is set below a tool call's `input` or `arguments`: what is in
/// there is the agent's data, and a key it happens to call `cache_control` is
/// content like any other.
/// One message, hashed the way the drift comparison hashes it: the provider's
/// `cache_control` markers left out, since a client moves them from turn to
/// turn without changing what the message says.
pub(crate) fn message_hash(message: &Value) -> u64 {
    let mut hash = Fnv::new();
    hash_value(&mut hash, message, false);
    hash.0
}

pub(super) fn hash_value(hash: &mut Fnv, value: &Value, opaque: bool) {
    match value {
        Value::Null => hash.mark(b'n'),
        Value::Bool(flag) => hash.mark(if *flag { b't' } else { b'f' }),
        Value::Number(number) => {
            hash.mark(b'#');
            hash.bytes(number.to_string().as_bytes());
        }
        Value::String(text) => {
            hash.mark(b's');
            hash.bytes(text.as_bytes());
        }
        Value::Array(items) => {
            hash.mark(b'[');
            for item in items {
                hash_value(hash, item, opaque);
            }
            hash.mark(b']');
        }
        Value::Object(object) => {
            hash.mark(b'{');
            for (key, item) in object {
                // A marker, not a schema property that happens to share its
                // name: the provider's is always `{"type": "ephemeral", …}`.
                if !opaque
                    && key == "cache_control"
                    && item.get("type").and_then(Value::as_str) == Some("ephemeral")
                {
                    continue;
                }
                hash.mark(b'k');
                hash.bytes(key.as_bytes());
                hash_value(hash, item, opaque || key == "input" || key == "arguments");
            }
            hash.mark(b'}');
        }
    }
}

fn hash_of(value: &Value) -> u64 {
    let mut hash = Fnv::new();
    hash_value(&mut hash, value, false);
    hash.0
}

/// One message, with a lone text block read as the string it stands for.
pub(super) fn hash_message(message: &Value) -> u64 {
    let lone_text = message
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| blocks.len() == 1)
        .and_then(|blocks| blocks[0].as_object())
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|block| block.get("text"))
        .filter(|text| text.is_string());
    let Some(text) = lone_text else {
        return hash_of(message);
    };
    let mut hash = Fnv::new();
    hash.mark(b'{');
    if let Some(object) = message.as_object() {
        for (key, item) in object {
            hash.mark(b'k');
            hash.bytes(key.as_bytes());
            hash_value(&mut hash, if key == "content" { text } else { item }, false);
        }
    }
    hash.mark(b'}');
    hash.0
}

/// Counts what `serde_json` would write, without writing it.
struct Counter(u64);

impl std::io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) fn size_of(value: &Value) -> u64 {
    let mut counter = Counter(0);
    // The counter cannot fail, and a `Value` always serializes.
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

pub(super) fn clamp(size: u64) -> u32 {
    u32::try_from(size).unwrap_or(u32::MAX)
}
