//! The app started by ssh to ask the user something (see `question`). The
//! answer goes to standard output.

use super::dialogs::*;
use crate::question::{Question, classify};
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

pub fn run(mtm: MainThreadMarker) -> ! {
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    #[allow(deprecated)] // `activate` alone does not come forward from behind the main app.
    app.activateIgnoringOtherApps(true);
    // For pasting a password.
    super::menus::build(mtm);
    let prompt = std::env::args().nth(1).unwrap_or_default();
    let hint = std::env::var("SSH_ASKPASS_PROMPT").ok();
    let ok = match classify(&prompt, hint.as_deref()) {
        Question::YesNo => {
            let yes = confirm(mtm, "Trust this server?", &prompt, "Trust");
            println!("{}", if yes { "yes" } else { "no" });
            true
        }
        Question::Allow => confirm(mtm, "ssh asks", &prompt, "Allow"),
        Question::Notice => {
            tell_now(mtm, "ssh", &prompt);
            true
        }
        Question::Secret => {
            let field = Field { kind: Kind::Secret, ..Field::new("", "") };
            let message = format!("{prompt}\n\nUsed for this connection only, and not saved.");
            match prompt_one(mtm, &message, field) {
                Some(s) => {
                    println!("{s}");
                    true
                }
                None => false,
            }
        }
    };
    std::process::exit(!ok as i32)
}

fn prompt_one(mtm: MainThreadMarker, message: &str, field: Field) -> Option<String> {
    super::dialogs::prompt(mtm, "ssh asks", message, vec![field], "Continue").map(|v| v.concat())
}
