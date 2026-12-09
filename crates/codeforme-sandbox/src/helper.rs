//! The helper process: the first step of the chain (see the crate docs).

use crate::status::{Message, Status};

/// Exit status of the helper when it could not set the sandbox up.
pub const EXIT_SETUP: i32 = 125;

/// Run as the helper; returns the process exit status. Not yet implemented: it reports
/// that to its caller.
pub fn helper_main() -> i32 {
    // SAFETY: nothing else in this process uses the descriptor.
    match unsafe { Status::from_inherited() } {
        Some(status) => status.send(&Message::Error(
            "the namespace sandbox is not implemented yet".into(),
        )),
        None => eprintln!("the namespace sandbox is not implemented yet"),
    }
    EXIT_SETUP
}
