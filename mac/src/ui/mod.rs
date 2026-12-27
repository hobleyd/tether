//! The AppKit front end. Everything here runs on the main thread.

mod askpass;
mod controller;
mod dialogs;
mod menus;
mod sidebar;
mod term;

use controller::Controller;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use objc2_foundation::{NSDictionary, NSLocale, NSNumber, NSUserDefaults};
use std::cell::OnceCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tether_core::client::Changed;
use tokio::runtime::Handle;

thread_local! {
    static CONTROLLER: OnceCell<Retained<Controller>> = const { OnceCell::new() };
}

fn with_controller(f: impl FnOnce(&Controller)) {
    // Kept alive by a reference of its own, not a borrow of the cell.
    if let Some(c) = CONTROLLER.with(|c| c.get().cloned()) {
        f(&c);
    }
}

/// Run `work` on the network threads, then `then` back here with its result.
fn after<T: Send + 'static>(
    rt: &Handle,
    mtm: MainThreadMarker,
    work: impl Future<Output = T> + Send + 'static,
    then: impl FnOnce(T) + 'static,
) {
    let then = MainThreadBound::new(then, mtm);
    rt.spawn(async move {
        let result = work.await;
        DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
            then.into_inner(mtm)(result);
        });
    });
}

/// A callback for network threads that runs `f` here, once per burst of calls.
fn coalesced(dirty: &'static AtomicBool, f: fn(&Controller)) -> Changed {
    Arc::new(move || {
        if !dirty.swap(true, Ordering::AcqRel) {
            DispatchQueue::main().exec_async(move || {
                dirty.store(false, Ordering::Release);
                with_controller(f);
            });
        }
    })
}

fn list_changed() -> Changed {
    static DIRTY: AtomicBool = AtomicBool::new(false);
    coalesced(&DIRTY, Controller::refresh_list)
}

fn terminal_changed() -> Changed {
    static DIRTY: AtomicBool = AtomicBool::new(false);
    coalesced(&DIRTY, Controller::refresh_terminal)
}

/// The terminal client inside the app, or beside it when run from a build.
fn bundled_tether(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    [dir.join("../Helpers/tether"), dir.join("tether")].into_iter().find_map(|p| p.canonicalize().ok())
}

/// Apps opened from the Finder lack what a login shell sets up. ssh and its
/// ProxyCommand need the first, and new sessions the second.
fn set_up_environment() {
    let path = std::env::var("PATH").unwrap_or_default();
    let mut dirs: Vec<String> = path.split(':').filter(|d| !d.is_empty()).map(Into::into).collect();
    let home = std::env::var("HOME").unwrap_or_default();
    for d in ["/usr/local/bin", "/opt/homebrew/bin", &format!("{home}/.local/bin")] {
        if !dirs.iter().any(|x| x == d) {
            dirs.push(d.into());
        }
    }
    let mut vars = vec![("PATH", dirs.join(":")), ("TERM_PROGRAM", "tether-mac".into())];
    vars.push(("TERM_PROGRAM_VERSION", tether::VERSION.into()));
    vars.push(("COLORTERM", "truecolor".into()));
    if ["LANG", "LC_ALL", "LC_CTYPE"].iter().all(|v| std::env::var_os(v).is_none()) {
        let locale = NSLocale::currentLocale();
        let country = locale.regionCode().map(|c| c.to_string()).unwrap_or_default();
        let name = format!("{}_{country}.UTF-8", locale.languageCode());
        // Not every pair exists, such as English in the Netherlands.
        let known = Path::new("/usr/share/locale").join(&name).is_dir();
        vars.push(("LANG", if known { name } else { "en_US.UTF-8".into() }));
    }
    for (k, v) in vars {
        // SAFETY: called before any other thread is started.
        unsafe { std::env::set_var(k, v) };
    }
}

/// The whole app. Does not return.
pub fn run() {
    let mtm = MainThreadMarker::new().expect("main runs on the main thread");
    if std::env::var_os("TETHER_ASKPASS").is_some() {
        askpass::run(mtm);
    }
    set_up_environment();
    if let Some(tether) = std::env::current_exe().ok().and_then(|exe| bundled_tether(&exe)) {
        tether::transport::set_program(tether);
    }
    let no = NSNumber::new_bool(false);
    // SAFETY: a dictionary of strings to property list values. Holding a key
    // must repeat it rather than offer accents.
    unsafe {
        let defaults = NSDictionary::from_slices(
            &[&*dialogs::ns("ApplePressAndHoldEnabled")],
            &[&*no as &objc2::runtime::AnyObject],
        );
        NSUserDefaults::standardUserDefaults().registerDefaults(&defaults);
    }

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    let controller = Controller::new(mtm);
    app.setDelegate(Some(ProtocolObject::from_ref(&*controller)));
    CONTROLLER.with(|c| c.set(controller).ok().expect("run is called once"));
    app.run();
}
