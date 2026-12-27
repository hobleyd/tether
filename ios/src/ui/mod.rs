//! The UIKit front end. Everything here runs on the main thread.

mod list;
mod term;
mod terminal;
mod widgets;

use crate::client::Changed;
use crate::servers::Store;
use crate::ssh;
use anyhow::{Context, Result};
use dispatch2::{DispatchQueue, MainThreadBound};
use list::ListController;
use objc2::rc::{Retained, Weak};
use objc2::{ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_foundation::{NSObjectProtocol, NSString};
use objc2_ui_kit::*;
use russh::keys::PrivateKey;
use security_framework::access_control::{ProtectionMode, SecAccessControl};
use security_framework::passwords::{PasswordOptions, generic_password, set_generic_password_options};
use std::cell::{OnceCell, RefCell};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use terminal::TerminalController;
use tokio::runtime::Runtime;

/// What the whole app shares.
struct App {
    rt: Runtime,
    store: RefCell<Store>,
    key: Arc<PrivateKey>,
    /// Problems from starting up, to show once.
    trouble: RefCell<Option<String>>,
    list: RefCell<Weak<ListController>>,
    terminal: RefCell<Weak<TerminalController>>,
}

thread_local! {
    static APP: OnceCell<&'static App> = const { OnceCell::new() };
}

fn app() -> &'static App {
    APP.with(|a| *a.get_or_init(|| Box::leak(Box::new(App::load()))))
}

impl App {
    fn load() -> App {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let mut trouble = vec![];
        let file = home.join("Library/Application Support/tether.toml");
        let store = Store::load(file).unwrap_or_else(|e| {
            trouble.push(format!("The saved servers could not be read: {e:#}"));
            Store::default()
        });
        let key = load_key().unwrap_or_else(|e| {
            trouble.push(format!(
                "The SSH key could not be kept, so this one lasts until the app closes: {e:#}"
            ));
            ssh::new_key().expect("making a key")
        });
        App {
            rt: Runtime::new().expect("starting the network threads"),
            store: RefCell::new(store),
            key: Arc::new(key),
            trouble: RefCell::new((!trouble.is_empty()).then(|| trouble.join("\n\n"))),
            list: RefCell::default(),
            terminal: RefCell::default(),
        }
    }
}

/// This phone's key, made on first use. It never leaves the keychain of this
/// device: not in backups, and not synchronised.
fn load_key() -> Result<PrivateKey> {
    const NOT_FOUND: i32 = -25300;
    let entry = || PasswordOptions::new_generic_password("au.com.sharpblue.tether", "ssh-key");
    match generic_password(entry()) {
        Ok(pem) => Ok(PrivateKey::from_openssh(&pem)?),
        // Only then: any other error must not replace a key that exists.
        Err(e) if e.code() == NOT_FOUND => {
            let key = ssh::new_key()?;
            let pem = key.to_openssh(Default::default())?;
            let mut options = entry();
            let mode = ProtectionMode::AccessibleWhenUnlockedThisDeviceOnly;
            options.set_access_control(SecAccessControl::create_with_protection(Some(mode), 0)?);
            set_generic_password_options(pem.as_bytes(), options).context("saving it")?;
            Ok(key)
        }
        Err(e) => Err(e).context("reading it"),
    }
}

/// Run `work` on the network threads, then `then` back here with its result.
fn after<T: Send + 'static>(
    mtm: MainThreadMarker,
    work: impl Future<Output = T> + Send + 'static,
    then: impl FnOnce(T) + 'static,
) {
    let then = MainThreadBound::new(then, mtm);
    app().rt.spawn(async move {
        let result = work.await;
        DispatchQueue::main().exec_async(move || {
            let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
            then.into_inner(mtm)(result);
        });
    });
}

/// A callback for network threads that runs `f` here, once per burst of calls.
fn coalesced(dirty: &'static AtomicBool, f: fn()) -> Changed {
    Arc::new(move || {
        if !dirty.swap(true, Ordering::AcqRel) {
            DispatchQueue::main().exec_async(move || {
                dirty.store(false, Ordering::Release);
                f();
            });
        }
    })
}

fn list_changed() -> Changed {
    static DIRTY: AtomicBool = AtomicBool::new(false);
    coalesced(&DIRTY, || {
        if let Some(l) = list() {
            l.refresh();
        }
    })
}

fn terminal_changed() -> Changed {
    static DIRTY: AtomicBool = AtomicBool::new(false);
    coalesced(&DIRTY, || {
        if let Some(t) = terminal() {
            t.refresh();
        }
    })
}

fn list() -> Option<Retained<ListController>> {
    app().list.borrow().load()
}
fn terminal() -> Option<Retained<TerminalController>> {
    app().terminal.borrow().load()
}

define_class!(
    #[unsafe(super(UIResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}
    unsafe impl UIApplicationDelegate for AppDelegate {}
);

#[derive(Default)]
struct SceneIvars {
    window: RefCell<Option<Retained<UIWindow>>>,
}

define_class!(
    // Named in Info.plist, where iOS looks it up.
    #[unsafe(super(UIResponder))]
    #[thread_kind = MainThreadOnly]
    #[name = "TetherSceneDelegate"]
    #[ivars = SceneIvars]
    struct SceneDelegate;

    impl SceneDelegate {
        #[unsafe(method_id(init))]
        fn init(this: objc2::rc::Allocated<Self>) -> Option<Retained<Self>> {
            let this = this.set_ivars(SceneIvars::default());
            unsafe { msg_send![super(this), init] }
        }
    }

    unsafe impl NSObjectProtocol for SceneDelegate {}

    unsafe impl UISceneDelegate for SceneDelegate {
        #[unsafe(method(scene:willConnectToSession:options:))]
        fn will_connect(&self, scene: &UIScene, _: &UISceneSession, _: &UISceneConnectionOptions) {
            let mtm = self.mtm();
            let Some(scene) = scene.downcast_ref::<UIWindowScene>() else { return };
            let window = UIWindow::initWithWindowScene(UIWindow::alloc(mtm), scene);
            window.setOverrideUserInterfaceStyle(UIUserInterfaceStyle::Dark);
            let list = ListController::new(mtm);
            *app().list.borrow_mut() = Weak::from_retained(&list);
            let nav = UINavigationController::initWithRootViewController(UINavigationController::alloc(mtm), &list);
            window.setRootViewController(Some(&nav));
            window.makeKeyAndVisible();
            *self.ivars().window.borrow_mut() = Some(window);
        }

        // Networking stops while the app is suspended, and connections are
        // usually dead afterwards.
        #[unsafe(method(sceneWillEnterForeground:))]
        fn will_enter_foreground(&self, _: &UIScene) {
            if let Some(t) = terminal() {
                t.wake();
            } else if let Some(l) = list() {
                l.set_active(true);
            }
        }

        #[unsafe(method(sceneDidEnterBackground:))]
        fn did_enter_background(&self, _: &UIScene) {
            if let Some(l) = list() {
                l.set_active(false);
            }
        }
    }

    unsafe impl UIWindowSceneDelegate for SceneDelegate {
        #[unsafe(method_id(window))]
        fn window(&self) -> Option<Retained<UIWindow>> {
            self.ivars().window.borrow().clone()
        }

        #[unsafe(method(setWindow:))]
        fn set_window(&self, window: Option<&UIWindow>) {
            *self.ivars().window.borrow_mut() = window.map(|w| w.retain());
        }
    }
);

/// Called by `main`. Does not return.
#[unsafe(no_mangle)]
pub extern "C" fn tether_main() {
    let mtm = MainThreadMarker::new().expect("main runs on the main thread");
    // Registers the class before iOS looks for it by name.
    let _ = SceneDelegate::class();
    UIApplication::main(None, Some(&NSString::from_class(AppDelegate::class())), mtm);
}
