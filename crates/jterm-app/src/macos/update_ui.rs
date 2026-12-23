//! Native macOS AppKit dialogs and background coordinator for JTerm GitHub Releases auto-update.

use crate::updater::install::{InstallOutcome, UpdateTarget};
use crate::updater::{format_release_notes_preview, ReleaseInfo, UpdateCheckResult};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertStyle,
    NSAlertThirdButtonReturn, NSWorkspace,
};
use objc2_foundation::{NSString, NSURL};

pub enum UpdateUiMessage {
    CheckFinished {
        manual: bool,
        result: Result<UpdateCheckResult, String>,
    },
    InstallStage(String),
    InstallFinished {
        version: String,
        result: Result<InstallOutcome, String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdatePromptChoice {
    InstallAndRelaunch,
    Later,
    OpenReleasePage,
    SkipVersion,
}

pub fn open_url_in_browser(url: &str) {
    if let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) {
        NSWorkspace::sharedWorkspace().openURL(&ns_url);
    }
}

pub fn show_update_available_alert(
    mtm: MainThreadMarker,
    current_version: &str,
    release: &ReleaseInfo,
    target: Option<&UpdateTarget>,
) -> UpdatePromptChoice {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str("A new version of JTerm is available!"));

    let notes = format_release_notes_preview(&release.body, 700);
    let mut info = format!(
        "JTerm v{} is available (you currently have v{}).",
        release.version, current_version
    );
    if !notes.is_empty() {
        info.push_str("\n\nRelease Notes:\n");
        info.push_str(&notes);
    }
    alert.setInformativeText(&NSString::from_str(&info));

    let primary_label = match target {
        Some(UpdateTarget::MacAppBundle(_)) => "Install & Relaunch",
        _ => "Install Update",
    };
    alert.addButtonWithTitle(&NSString::from_str(primary_label));
    let later_btn = alert.addButtonWithTitle(&NSString::from_str("Later"));
    later_btn.setKeyEquivalent(&NSString::from_str("\x1b"));
    alert.addButtonWithTitle(&NSString::from_str("Open Release Page"));
    alert.addButtonWithTitle(&NSString::from_str("Skip This Version"));

    let resp = alert.runModal();
    if resp == NSAlertFirstButtonReturn {
        UpdatePromptChoice::InstallAndRelaunch
    } else if resp == NSAlertSecondButtonReturn {
        UpdatePromptChoice::Later
    } else if resp == NSAlertThirdButtonReturn {
        UpdatePromptChoice::OpenReleasePage
    } else {
        UpdatePromptChoice::SkipVersion
    }
}

pub fn show_up_to_date_alert(mtm: MainThreadMarker, current_version: &str) {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str("You're up to date!"));
    alert.setInformativeText(&NSString::from_str(&format!(
        "JTerm v{current_version} is currently the newest version available."
    )));
    alert.addButtonWithTitle(&NSString::from_str("OK"));
    alert.runModal();
}

pub fn show_update_error_alert(
    mtm: MainThreadMarker,
    title: &str,
    message: &str,
    releases_url: &str,
) {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Warning);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(message));
    alert.addButtonWithTitle(&NSString::from_str("OK"));
    alert.addButtonWithTitle(&NSString::from_str("Open Releases Page"));
    let resp = alert.runModal();
    if resp == NSAlertSecondButtonReturn {
        open_url_in_browser(releases_url);
    }
}

pub fn show_binary_updated_alert(mtm: MainThreadMarker, version: &str, path: &std::path::Path) {
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str(&format!(
        "JTerm v{version} Installed"
    )));
    alert.setInformativeText(&NSString::from_str(&format!(
        "Updated binary written to {}.\nRestart JTerm to run the new version.",
        path.display()
    )));
    alert.addButtonWithTitle(&NSString::from_str("OK"));
    alert.runModal();
}
