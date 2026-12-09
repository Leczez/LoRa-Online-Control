//! The settings a phone writes over Bluetooth arrive in chunks (a write is
//! at most ~180 bytes); `{"save":true}` commits what came before. Pure.

/// The write that commits the settings sent before it.
pub const SAVE: &[u8] = br#"{"save":true}"#;
/// More than this is not a settings document.
pub const MAX: usize = 2048;

#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Keep sending.
    More,
    /// The whole document, to validate and save.
    Commit(String),
    /// Over MAX bytes: dropped, start over.
    TooLong,
    /// Not UTF-8: dropped, start over.
    Bad,
}

#[derive(Default)]
pub struct Assembler {
    buf: Vec<u8>,
}

impl Assembler {
    pub fn push(&mut self, chunk: &[u8]) -> Step {
        if chunk == SAVE {
            let doc = std::mem::take(&mut self.buf);
            return String::from_utf8(doc).map_or(Step::Bad, Step::Commit);
        }
        if self.buf.len() + chunk.len() > MAX {
            self.buf.clear();
            return Step::TooLong;
        }
        self.buf.extend_from_slice(chunk);
        Step::More
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_assembly() {
        let mut a = Assembler::default();
        assert_eq!(a.push(br#"{"addr":"#), Step::More);
        assert_eq!(a.push(b"12}"), Step::More);
        assert_eq!(a.push(SAVE), Step::Commit(r#"{"addr":12}"#.to_string()));
        assert_eq!(a.push(SAVE), Step::Commit(String::new()), "starts over after a commit");
    }

    #[test]
    fn oversize_rejected_and_reset() {
        let mut a = Assembler::default();
        let big = vec![b'x'; 200];
        let mut last = Step::More;
        for _ in 0..11 {
            last = a.push(&big);
        }
        assert_eq!(last, Step::TooLong);
        assert_eq!(a.push(b"{}"), Step::More, "starts over");
        assert_eq!(a.push(SAVE), Step::Commit("{}".to_string()));
    }

    #[test]
    fn not_utf8_is_too_long_or_bad() {
        let mut a = Assembler::default();
        a.push(&[0xff, 0xfe]);
        assert_eq!(a.push(SAVE), Step::Bad);
    }
}
