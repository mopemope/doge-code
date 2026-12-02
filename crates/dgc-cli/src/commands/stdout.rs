//! Fallible stdout writes for the command-line subcommands.

use std::error::Error;
use std::fmt;
use std::io;

#[derive(Debug)]
struct ClosedPipe;

impl fmt::Display for ClosedPipe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("stdout pipe closed")
    }
}

impl Error for ClosedPipe {}

pub fn is_closed(error: &(dyn Error + 'static)) -> bool {
    error.is::<ClosedPipe>()
}

pub fn write_error(error: io::Error) -> Box<dyn Error> {
    if error.kind() == io::ErrorKind::BrokenPipe {
        ClosedPipe.into()
    } else {
        error.into()
    }
}

macro_rules! write_line {
    ($($args:tt)*) => {{
        use std::io::Write as _;
        writeln!(std::io::stdout(), $($args)*).map_err($crate::commands::stdout::write_error)
    }};
}

pub(super) use write_line;
