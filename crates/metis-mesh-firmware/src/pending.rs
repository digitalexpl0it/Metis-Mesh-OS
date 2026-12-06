//! Shared pending-intent cells raised by Slint callbacks and drained in the render loop.

use alloc::rc::Rc;
use alloc::string::String;
use core::cell::{Cell, RefCell};

use crate::apps::MarketAction;

/// Files-app actions queued by explorer callbacks (drained in the main loop).
#[derive(Clone, Debug)]
pub enum FileAction {
    OpenPath(String),
    NavigateUp,
    OpenDir(i32),
    DeleteEntry(i32),
    RenameEntry(i32, String),
    FormatCard,
    FormatFlash,
}

/// Common Market / Files / Discover / chat pendings constructed early in boot.
pub struct Pending {
    pub market: Rc<RefCell<Option<MarketAction>>>,
    pub files: Rc<RefCell<Option<FileAction>>>,
    pub discover_scan: Rc<Cell<bool>>,
    /// Lowercase 16-char pubkey prefix hex.
    pub discover_add: Rc<RefCell<Option<String>>>,
    pub discover_fav: Rc<RefCell<Option<String>>>,
    pub discover_filter: Rc<Cell<Option<bool>>>,
    pub delete_contact: Rc<RefCell<Option<String>>>,
    pub add_contact: Rc<RefCell<Option<(String, String)>>>,
    /// Contacts "Block" action — lowercase 16-char pubkey prefix hex; drained to name + blocklist.
    pub block_contact: Rc<RefCell<Option<String>>>,
    pub wifi_pass: Rc<RefCell<Option<String>>>,
}

/// Clones an `Rc<Cell<_>>` and returns a callback that stores a value (no-arg hooks).
#[macro_export]
macro_rules! intent {
    ($rc:expr, $value:expr) => {{
        let pending = $rc.clone();
        move || {
            pending.set($value);
        }
    }};
}

/// Clones an `Rc<RefCell<Option<_>>>` and returns a closure that assigns `Some(...)`.
#[macro_export]
macro_rules! intent_some {
    ($rc:expr, $value:expr) => {{
        let pending = $rc.clone();
        move || {
            *pending.borrow_mut() = Some($value);
        }
    }};
}

impl Pending {
    pub fn new() -> Self {
        Self {
            market: Rc::new(RefCell::new(None)),
            files: Rc::new(RefCell::new(None)),
            discover_scan: Rc::new(Cell::new(false)),
            discover_add: Rc::new(RefCell::new(None)),
            discover_fav: Rc::new(RefCell::new(None)),
            discover_filter: Rc::new(Cell::new(None)),
            delete_contact: Rc::new(RefCell::new(None)),
            add_contact: Rc::new(RefCell::new(None)),
            block_contact: Rc::new(RefCell::new(None)),
            wifi_pass: Rc::new(RefCell::new(None)),
        }
    }
}
