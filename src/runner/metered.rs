//! Counts the tokens that a CLI reports while its output goes on unchanged.

use super::tokens::{Meter, Tokens};
use super::worker::LONGEST_EVENT;
use serde_json::Value;
use std::io::{self, ErrorKind, Write};

/// Passes every byte on as it came, and reads the events in it on the side.
pub(super) struct Metered<'a> {
    to: &'a mut dyn Write,
    /// `None` for output that is no list of events, such as a plain answer.
    meter: Option<Meter>,
    line: Vec<u8>,
    /// The rest of a line that is too long to be an event.
    skip: bool,
}

impl<'a> Metered<'a> {
    pub(super) fn new(to: &'a mut dyn Write, meter: Option<Meter>) -> Self {
        Self {
            to,
            meter,
            line: Vec::new(),
            skip: false,
        }
    }

    /// What was counted in the whole output.
    pub(super) fn tokens(mut self) -> Tokens {
        self.finish_line();
        self.meter.map(|m| m.tokens()).unwrap_or_default()
    }

    fn count(&mut self, bytes: &[u8]) {
        if self.meter.is_none() {
            return;
        }
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            if !self.skip {
                self.line.extend_from_slice(part);
            }
            if self.line.len() > LONGEST_EVENT {
                self.line = Vec::new();
                self.skip = true;
            }
            if part.ends_with(b"\n") {
                self.finish_line();
            }
        }
    }

    fn finish_line(&mut self) {
        self.skip = false;
        let line = std::mem::take(&mut self.line);
        let (Some(meter), Ok(event)) = (&mut self.meter, serde_json::from_slice::<Value>(&line))
        else {
            return;
        };
        // Claude prints all its events as one list when it is told to be verbose.
        for event in event
            .as_array()
            .map_or(std::slice::from_ref(&event), Vec::as_slice)
        {
            meter.read(event);
        }
    }
}

impl Write for Metered<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let sent = self.to.write(bytes);
        match &sent {
            Ok(n) => self.count(&bytes[..*n]),
            // It is written again.
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // Nobody reads any more, but the tokens were used.
            Err(_) => self.count(bytes),
        }
        sent
    }

    fn flush(&mut self) -> io::Result<()> {
        self.to.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::tokens::{Coverage, samples};
    use crate::runner::worker::Cli;

    fn metered(cli: Cli, chunks: &[&[u8]]) -> (Vec<u8>, Tokens) {
        let mut out = Vec::new();
        let mut metered = Metered::new(&mut out, Some(Meter::new(cli, "asked")));
        for chunk in chunks {
            metered.write_all(chunk).unwrap();
        }
        let tokens = metered.tokens();
        (out, tokens)
    }

    #[test]
    fn output_passes_unchanged_however_it_is_cut_and_is_counted() {
        let list = format!(
            "[{}]",
            (samples::CLAUDE_FINISHED.lines())
                .collect::<Vec<_>>()
                .join(",")
        );
        let result = samples::CLAUDE_FINISHED.lines().last().unwrap();
        let notes = format!("\u{1b}[1mnote\r\n\n{}", samples::CODEX_FINISHED);
        for (cli, text, input) in [
            (Cli::Claude, list.as_str(), 10),
            (Cli::Claude, result, 10),
            (Cli::Codex, notes.trim_end(), 14_077),
            (Cli::Agy, samples::AGY_FINISHED, 37_143),
        ] {
            let mut bytes = b"\xff\xfe\n".to_vec();
            bytes.extend_from_slice(text.as_bytes());
            for size in [1, 7, 8192, usize::MAX] {
                let chunks: Vec<&[u8]> = bytes.chunks(size).collect();
                let (out, tokens) = metered(cli, &chunks);
                assert_eq!(out, bytes);
                assert_eq!(tokens.coverage(), Coverage::Complete, "{cli:?} {size}");
                let sum: u64 = tokens.by_model().values().map(|c| c.input).sum();
                assert_eq!(sum, input);
            }
        }
    }

    #[test]
    fn a_line_that_is_too_long_passes_and_the_next_one_counts() {
        let long = vec![b'x'; LONGEST_EVENT + 1];
        let (out, tokens) = metered(
            Cli::Codex,
            &[&long, b"y\n", samples::CODEX_FINISHED.as_bytes()],
        );
        assert_eq!(out.len(), long.len() + 2 + samples::CODEX_FINISHED.len());
        assert_eq!(tokens.coverage(), Coverage::Complete);
    }

    #[test]
    fn a_reader_that_went_away_costs_no_counts() {
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut closed = Closed;
        let mut metered = Metered::new(&mut closed, Some(Meter::new(Cli::Codex, "asked")));
        for line in samples::CODEX_FINISHED.split_inclusive('\n') {
            assert!(metered.write_all(line.as_bytes()).is_err());
        }
        assert_eq!(metered.tokens().coverage(), Coverage::Complete);
    }
}
