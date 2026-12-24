use std::fs::File;
use std::io::{self, Write};
use std::path::Path;

use cyberspine_runtime::{MuscleCommand, Scheduler, TickRef};

/// One line per tick, in the image's muscle order.
pub struct Trace {
    names: Vec<String>,
    next: u64,
    dropped: u64,
    broken: bool,
    sink: Sink,
}

enum Sink {
    Stdout,
    File(File),
}

impl Trace {
    pub fn stdout(names: &[String]) -> Self {
        Self::new(names, Sink::Stdout)
    }

    pub fn file(path: &Path, names: &[String]) -> io::Result<Self> {
        Ok(Self::new(names, Sink::File(File::create(path)?)))
    }

    fn new(names: &[String], sink: Sink) -> Self {
        Self {
            names: names.to_vec(),
            next: 0,
            dropped: 0,
            broken: false,
            sink,
        }
    }

    pub fn header(&mut self) -> io::Result<()> {
        let line = header_line(&self.names);
        match self.write_line(&line) {
            Ok(()) => Ok(()),
            Err(error) => self.fail(error),
        }
    }

    pub fn drain(&mut self, scheduler: &Scheduler) -> io::Result<()> {
        for tick in scheduler.trace() {
            if tick.now < self.next {
                continue;
            }
            self.next = tick.now.saturating_add(1);
            let line = row_line(&tick);
            if let Err(error) = self.write_line(&line) {
                return self.fail(error);
            }
        }

        let dropped = scheduler.trace_dropped();
        if dropped > self.dropped {
            self.dropped = dropped;
            eprintln!("warning: the trace ring dropped {dropped} tick(s); the trace is incomplete");
        }
        Ok(())
    }

    pub fn is_broken(&self) -> bool {
        self.broken
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        match &mut self.sink {
            Sink::Stdout => {
                let mut out = io::stdout().lock();
                out.write_all(line.as_bytes())
            }
            Sink::File(file) => file.write_all(line.as_bytes()),
        }
    }

    fn fail(&mut self, error: io::Error) -> io::Result<()> {
        if error.kind() == io::ErrorKind::BrokenPipe {
            self.broken = true;
            Ok(())
        } else {
            Err(error)
        }
    }
}

fn header_line(names: &[String]) -> String {
    let mut line = String::from("tick");
    for name in names {
        line.push('\t');
        line.push_str(name);
    }
    line.push('\n');
    line
}

fn row_line(tick: &TickRef<'_>) -> String {
    use std::fmt::Write as _;

    let mut line = tick.now.to_string();
    for command in tick.commands {
        line.push('\t');
        match command {
            Some(MuscleCommand::F32(value)) => {
                let _ = write!(line, "{value}");
            }
            Some(MuscleCommand::I32(value)) => {
                let _ = write!(line, "{value}");
            }
            // `{:?}` for a string is quoted and escaped, which is the closest
            // thing to a JSON value a TSV column can hold.
            Some(MuscleCommand::Str(value)) => {
                let _ = write!(line, "{value:?}");
            }
            None => line.push('-'),
        }
    }
    line.push('\n');
    line
}
