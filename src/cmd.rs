mod util;

use std::{env, str::FromStr};

use bpaf::{Args, Bpaf};
use clavy::{
    error::{Error, Result},
    observer::{
        input_source::{
            InputSourceState, input_source, kTISNotifySelectedKeyboardInputSourceChanged,
            set_input_source,
        },
        notification::{
            APP_HIDDEN_NOTIFICATION, FOCUSED_WINDOW_CHANGED_NOTIFICATION,
            LOCAL_NOTIFICATION_CENTER, NotificationObserver,
        },
        workspace::WorkspaceObserver,
    },
    service::{self, Service},
    util::{
        bundle_id_from_current_app, bundle_id_from_notification, bundle_id_from_pid,
        has_ax_privileges,
    },
};
use libc::pid_t;
use objc2::rc::Retained;
use objc2_app_kit::{NSWorkspace, NSWorkspaceDidActivateApplicationNotification};
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSNumber, NSString};
use smol::channel;
use tracing::{Level, debug, event, event_enabled, info, warn};

use self::util::FalseyBool;
use crate::_built::GIT_VERSION;

// TODO: Replace this with `.unwrap_or()` when it's available in `const`.
const VERSION: &str = match GIT_VERSION {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// An input source switching daemon for macOS.
#[derive(Clone, Debug, Bpaf)]
#[bpaf(options, version(VERSION))]
pub struct Clavy {
    #[bpaf(external)]
    no_color: NoColor,

    /// Comma-separated bundle IDs to detect popup windows for.
    #[bpaf(
        long,
        env("CLAVY_DETECT_POPUP"),
        argument("BUNDLE_IDS"),
        parse(|s| Ok::<Vec<_>, !>(s.split(',').map(str::to_owned).collect())),
        many,
        map(|nested| nested.into_iter().flatten().collect()),
    )]
    detect_popup: Vec<String>,

    #[bpaf(external)]
    subcmd: Subcmd,
}

#[derive(Clone, Copy, Debug, Bpaf)]
pub enum NoColor {
    // NOTE: We place the variant with `env()` first so that it becomes the
    // default when the env var is set without an explicit CLI flag.
    Value {
        /// Do not use colors in terminal output.
        #[bpaf(long, env("NO_COLOR"), argument("BOOL"), adjacent)]
        no_color: FalseyBool,
    },
    Switch {
        /// Do not use colors in terminal output.
        #[bpaf(long)]
        no_color: bool,
    },
}

impl From<NoColor> for bool {
    fn from(nc: NoColor) -> Self {
        match nc {
            NoColor::Value { no_color } => no_color.0,
            NoColor::Switch { no_color } => no_color,
        }
    }
}

#[derive(Clone, Debug, Bpaf)]
#[bpaf(fallback(Subcmd::Launch))]
pub enum Subcmd {
    /// Launch the daemon directly in the console.
    #[bpaf(command)]
    Launch,

    /// Install the service.
    #[bpaf(command)]
    Install,

    /// Uninstall the service.
    #[bpaf(command)]
    Uninstall,

    /// Reinstall the service.
    #[bpaf(command)]
    Reinstall,

    /// Start the service.
    #[bpaf(command)]
    Start,

    /// Stop the service.
    #[bpaf(command)]
    Stop,

    /// Restart the service.
    #[bpaf(command)]
    Restart,

    /// Print the shell completion script.
    #[bpaf(command)]
    Completion {
        /// Shell to generate the completion script for.
        #[bpaf(positional)]
        shell: String,
    },
}

impl Clavy {
    pub fn dispatch(self) -> Result<()> {
        tracing_subscriber::fmt()
            .compact()
            .with_ansi(!bool::from(self.no_color))
            .with_max_level(
                env::var_os("RUST_LOG")
                    .and_then(|s| Level::from_str(&s.to_string_lossy()).ok())
                    .unwrap_or(Level::INFO),
            )
            .init();

        if !has_ax_privileges() {
            warn!(
                "it looks like required accessibility privileges have not been granted yet, and the service might exit immediately on startup..."
            );
            warn!(
                "to fix this issue, you may need to update your configuration in `System Settings > Privacy & Security > Accessibility`"
            );
        }

        let detect_popup = &self.detect_popup;
        let service = || Service::try_new(service::ID, detect_popup);

        match self.subcmd {
            Subcmd::Launch => match launch(detect_popup) {
                Ok(()) => (),
                // HACK: Exit with code 0 if the error is
                // [`AxPrivilegesNotDetected`] to avoid spamming macOS'
                // accessibility permissions dialog. Since a certain release of
                // macOS 26, the system will get very angry if we do it the old
                // way.
                // See: <https://github.com/karinushka/paneru/issues/154#issuecomment-4147607462>
                Err(e @ Error::AxPrivilegesNotDetected) => warn!("{e}"),
                Err(e) => return Err(e),
            },
            Subcmd::Install => service()?.install()?,
            Subcmd::Uninstall => service()?.uninstall()?,
            Subcmd::Reinstall => service()?.reinstall()?,
            Subcmd::Start => service()?.start()?,
            Subcmd::Stop => service()?.stop()?,
            Subcmd::Restart => service()?.restart()?,
            Subcmd::Completion { shell } => {
                let arg = format!("--bpaf-complete-style-{}", shell.to_ascii_lowercase());
                clavy()
                    .run_inner(Args::from(&[arg][..]).set_name("clavy"))
                    .map_err(|_| Error::InvalidInput(format!("unsupported shell `{shell}`")))?;
            }
        }
        Ok(())
    }
}

#[expect(clippy::too_many_lines)]
fn launch<S: AsRef<str>>(detect_popup: impl IntoIterator<Item = S>) -> Result<()> {
    const NOTIF_NAME_LVL: Level = Level::DEBUG;
    let activation_signal = |notif: &NSNotification, bundle_id: Retained<NSString>| {
        (
            event_enabled!(NOTIF_NAME_LVL).then(|| notif.name().to_string()),
            bundle_id.to_string(),
        )
    };

    if !has_ax_privileges() {
        return Err(Error::AxPrivilegesNotDetected);
    }

    info!("Hello from clavy!");

    let input_source_state = InputSourceState::new();
    let (activation_tx, activation_rx) = channel::unbounded();
    let (input_source_tx, input_source_rx) = channel::unbounded();

    let _workspace_observer = WorkspaceObserver::new(detect_popup);

    let _focused_window_observer = NotificationObserver::new(
        LOCAL_NOTIFICATION_CENTER.clone(),
        &NSString::from_str(FOCUSED_WINDOW_CHANGED_NOTIFICATION),
        {
            let tx = activation_tx.clone();
            move |notif| unsafe {
                let notif = notif.as_ref();
                let Some(pid) = notif.object() else {
                    return;
                };
                let pid: pid_t = Retained::cast_unchecked::<NSNumber>(pid).as_i32();
                let Some(bundle_id) = bundle_id_from_pid(pid) else {
                    return;
                };
                let tx = tx.clone();
                let signal = activation_signal(notif, bundle_id);
                smol::spawn(async move { tx.send(signal).await.unwrap() }).detach();
            }
        },
    );

    let _app_hidden_observer = NotificationObserver::new(
        LOCAL_NOTIFICATION_CENTER.clone(),
        &NSString::from_str(APP_HIDDEN_NOTIFICATION),
        {
            let tx = activation_tx.clone();
            move |notif| unsafe {
                let notif = notif.as_ref();
                let Some(bundle_id) = bundle_id_from_current_app() else {
                    return;
                };
                let tx = tx.clone();
                let signal = activation_signal(notif, bundle_id);
                smol::spawn(async move { tx.send(signal).await.unwrap() }).detach();
            }
        },
    );

    let _did_activate_app_observer = unsafe {
        NotificationObserver::new(
            NSWorkspace::sharedWorkspace().notificationCenter(),
            NSWorkspaceDidActivateApplicationNotification,
            {
                let tx = activation_tx;
                move |notif| {
                    let notif = notif.as_ref();
                    let Some(bundle_id) = bundle_id_from_notification(notif) else {
                        return;
                    };
                    let tx = tx.clone();
                    let signal = activation_signal(notif, bundle_id);
                    smol::spawn(async move { tx.send(signal).await.unwrap() }).detach();
                }
            },
        )
    };

    smol::spawn({
        let input_source_state = input_source_state.clone();
        async move {
            let mut prev_app = None;
            while let Ok((notif, curr_app)) = activation_rx.recv().await {
                if prev_app.as_ref() == Some(&curr_app) {
                    continue;
                }
                prev_app = Some(curr_app.clone());
                event!(
                    NOTIF_NAME_LVL,
                    "detected activation of app `{curr_app}` via `{notif}`",
                    // Unwrapping is safe here because we only send `Some()`
                    // with this level.
                    notif = notif.unwrap()
                );
                if let Some(old_src) = input_source_state.load(&curr_app)
                    && set_input_source(&old_src)
                {
                    continue;
                }
                let Some(new_src) = input_source() else {
                    warn!("failed to get current input source for `{curr_app}`");
                    continue;
                };
                debug!("registering input source for `{curr_app}` as `{new_src}`");
                input_source_state.save(curr_app, new_src);
            }
        }
    })
    .detach();

    let _curr_input_source_observer = unsafe {
        NotificationObserver::new(
            Retained::cast_unchecked(NSDistributedNotificationCenter::defaultCenter()),
            kTISNotifySelectedKeyboardInputSourceChanged.as_ref(),
            move |_| {
                smol::spawn({
                    let tx = input_source_tx.clone();
                    let Some(src) = input_source() else {
                        warn!("failed to get current input source after change");
                        return;
                    };
                    async move { tx.send(src).await.unwrap() }
                })
                .detach();
            },
        )
    };

    smol::spawn(async move {
        let mut prev: Option<String> = None;
        while let Ok(src) = input_source_rx.recv().await {
            if prev.as_ref() == Some(&src) {
                continue;
            }
            prev = Some(src.clone());
            let Some(curr_app) = bundle_id_from_current_app() else {
                warn!("failed to get bundle ID from current app");
                continue;
            };
            debug!("updating input source for `{curr_app}` to `{src}`");
            input_source_state.save(curr_app.to_string(), src);
        }
    })
    .detach();

    CFRunLoop::run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use bpaf::Parser;

    use super::*;

    #[test]
    fn parse_no_color() -> Result<(), bpaf::ParseFailure> {
        let parser = no_color().to_options();
        let parse = |args| parser.run_inner(args).map(Into::into);

        assert!(parse(&["--no-color"])?);
        assert!(parse(&["--no-color=yes"])?);
        assert!(parse(&["--no-color=potato"])?);
        assert!(!parse(&["--no-color=no"])?);
        assert!(!parse(&["--no-color=f"])?);

        Ok(())
    }
}
