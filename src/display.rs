//! Displayed text, with the home directory shortened to `~`.
use std::{
    ffi::{OsStr, OsString},
    io::{self, Write},
    os::unix::ffi::OsStrExt,
};

/// Replace the home directory at the start of every path in `text`.
pub fn fold(text: &[u8], home: Option<&OsStr>) -> Vec<u8> {
    let Some(home) = home.map(OsStr::as_bytes).filter(|home| !home.is_empty()) else {
        return text.to_vec();
    };
    if text == home {
        return b"~".to_vec();
    }
    let prefix = [home, b"/"].concat();
    let mut folded = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = find(rest, &prefix) {
        folded.extend_from_slice(&rest[..start]);
        folded.extend_from_slice(b"~/");
        rest = &rest[start + prefix.len()..];
    }
    folded.extend_from_slice(rest);
    folded
}

fn find(text: &[u8], pattern: &[u8]) -> Option<usize> {
    text.windows(pattern.len())
        .position(|window| window == pattern)
}

/// Shortens home paths within each write. Remembers a reader that went away.
pub struct FoldWriter<W> {
    output: W,
    home: Option<OsString>,
    broken: bool,
}

impl<W: Write> FoldWriter<W> {
    pub fn new(output: W, home: Option<&OsStr>) -> Self {
        Self {
            output,
            home: home.map(OsStr::to_owned),
            broken: false,
        }
    }

    /// Whether a write failed because nothing reads the output any more.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    fn note(&mut self, result: io::Result<()>) -> io::Result<()> {
        if let Err(error) = &result {
            self.broken |= error.kind() == io::ErrorKind::BrokenPipe;
        }
        result
    }
}

impl<W: Write> Write for FoldWriter<W> {
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        let folded = fold(text, self.home.as_deref());
        let result = self.output.write_all(&folded);
        self.note(result)?;
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let result = self.output.flush();
        self.note(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_whole_home_paths_only() {
        let home = Some(OsStr::new("/home/dev"));
        for (text, want) in [
            ("/home/dev", "~"),
            ("/home/dev/a", "~/a"),
            ("[/home/dev/a] /home/dev/b\n", "[~/a] ~/b\n"),
            ("/home/developer/a", "/home/developer/a"),
            ("at /home/dev\n", "at /home/dev\n"),
            ("/tmp/a", "/tmp/a"),
            ("", ""),
        ] {
            assert_eq!(fold(text.as_bytes(), home), want.as_bytes(), "{text}");
            assert_eq!(fold(text.as_bytes(), None), text.as_bytes());
            assert_eq!(fold(text.as_bytes(), Some(OsStr::new(""))), text.as_bytes());
        }
    }

    #[test]
    fn writes_report_a_missing_reader() {
        let (reader, writer) = io::pipe().unwrap();
        let mut output = FoldWriter::new(writer, Some(OsStr::new("/home/dev")));
        output.write_all(b"/home/dev/a").unwrap();
        output.flush().unwrap();
        assert!(!output.is_broken());
        drop(reader);
        assert!(output.write_all(b"x").is_err() && output.is_broken());
    }
}
