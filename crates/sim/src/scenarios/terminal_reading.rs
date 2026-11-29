//! Check the rendered rows on either side of a burst of PTY output.
use anyhow::{Result, ensure};
use canban_terminal::model::Model;

pub(super) struct TerminalReading {
    model: Model,
    next_line: u32,
}

impl TerminalReading {
    pub(super) fn new() -> Self {
        let mut session = Self {
            model: Model::new(40, 8),
            next_line: 0,
        };
        session.append(64);
        session
    }

    fn append(&mut self, count: u32) {
        for _ in 0..count {
            self.model
                .write(format!("output {:06}\r\n", self.next_line).as_bytes());
            self.next_line += 1;
        }
    }

    fn rows(&mut self) -> Vec<String> {
        self.model
            .frame()
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|c| c.text)
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    pub(super) fn output(&mut self, history: bool, count: u32) -> Result<()> {
        self.model.scroll_to_bottom();
        let latest = format!("output {:06}", self.next_line - 1);
        ensure!(
            self.rows().contains(&latest),
            "jump to latest missed the last row"
        );
        if history {
            self.model.scroll(-16);
        }
        let before = self.rows();
        ensure!(
            before.contains(&latest) != history,
            "scrollback did not move"
        );
        self.append(count);
        let after = self.rows();
        if history {
            ensure!(after == before, "PTY output moved historical rows");
        } else {
            ensure!(
                after.contains(&format!("output {:06}", self.next_line - 1)),
                "live viewport stopped following output"
            );
        }
        Ok(())
    }
}
