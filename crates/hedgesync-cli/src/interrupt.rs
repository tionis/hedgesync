//! Ctrl+C for commands that finish cleanly (a last sync, a flush) instead
//! of dying: after [`install`], SIGINT and SIGTERM only set a flag that
//! their loops check. A second Ctrl+C exits at once.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn install() {
    let _ = ctrlc::set_handler(|| {
        if REQUESTED.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
    });
}

pub fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}
