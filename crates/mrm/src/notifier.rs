//! Notification dispatch.
//!
//! Two backends:
//!   - Local desktop via `notify-rust` (D-Bus / mako). Always compiled.
//!   - Remote push via ntfy.sh, gated behind the `ntfy` Cargo feature.
//!
//! Notifications are grouped: up to 8 titles in one notification body,
//! then "…and N more". Errors are swallowed so a broken backend never
//! crashes the coordinator.

use std::sync::atomic::{AtomicBool, Ordering};

use notify_rust::Notification;

use crate::config::NotificationsConfig;

/// True only when this build and config can push to the phone: the `ntfy`
/// feature is compiled in and an enabled `[notifications.ntfy]` block exists.
/// Only such a host may claim chapters (`db::claim_unnotified`); anyone else
/// leaves them for the notifying host.
pub fn can_push(n: &NotificationsConfig) -> bool {
    cfg!(feature = "ntfy") && n.ntfy.as_ref().is_some_and(|c| c.enabled)
}

/// Send a grouped desktop notification for newly-updated manhwa titles.
///
/// - Empty slice → no-op.
/// - 1 title → "New chapters available" / "{title}".
/// - 2+ titles → "{N} manhwa updated" / bullet list (max 8, then "…and N more").
pub fn send_grouped(titles: &[String]) {
    if titles.is_empty() {
        return;
    }

    if NO_DESKTOP.load(Ordering::Relaxed) {
        return;
    }

    let (summary, body) = build_summary_body(titles);

    let result = Notification::new()
        .appname("mrm")
        .summary(&summary)
        .body(&body)
        .show();

    if let Err(e) = result {
        let msg = e.to_string();
        if no_notification_server(&msg) {
            NO_DESKTOP.store(true, Ordering::Relaxed);
            eprintln!(
                "mrm: no desktop notification server here; desktop notifications off until restart"
            );
        } else {
            eprintln!("mrm: notification error: {msg}");
        }
    }
}

/// Set once a desktop notification found no notification server on the
/// session bus (a headless host such as the daemon box, which pushes through
/// ntfy instead). Asking again every poll would only log the same error.
static NO_DESKTOP: AtomicBool = AtomicBool::new(false);

/// Whether a notify-rust error means nothing on the bus serves notifications,
/// as opposed to a passing failure of one that does.
fn no_notification_server(err: &str) -> bool {
    err.contains("org.freedesktop.DBus.Error.ServiceUnknown")
}

/// Send the same grouped notification to ntfy.sh / a self-hosted ntfy server.
/// `ids` are the series behind `titles`; tapping the push opens mrm-phone
/// on that series (one) or on the library (several).
///
/// No-op when the `ntfy` feature is disabled, when the title list is empty,
/// or when no `[notifications.ntfy]` block is configured. Errors are logged
/// to stderr but never propagated.
#[cfg(feature = "ntfy")]
pub async fn send_grouped_remote(
    notifications: &NotificationsConfig,
    titles: &[String],
    ids: &[i64],
) {
    if titles.is_empty() {
        return;
    }
    let Some(ntfy_cfg) = notifications.ntfy.as_ref() else {
        return;
    };

    let (summary, body) = build_summary_body(titles);
    crate::ntfy::dispatch(ntfy_cfg, &summary, &body, click_url(ids).as_deref()).await;
}

#[cfg(not(feature = "ntfy"))]
pub async fn send_grouped_remote(
    _notifications: &NotificationsConfig,
    _titles: &[String],
    _ids: &[i64],
) {
}

/// ntfy `Click` target for the claimed series: one → its mrm-phone page,
/// several → the library, none → no click action.
#[cfg_attr(not(feature = "ntfy"), allow(dead_code))]
pub(crate) fn click_url(ids: &[i64]) -> Option<String> {
    match ids {
        [] => None,
        [id] => Some(format!("mrmphone://series/{id}")),
        _ => Some("mrmphone://library".to_string()),
    }
}

/// Build the (summary, body) pair shared by every notification backend.
pub(crate) fn build_summary_body(titles: &[String]) -> (String, String) {
    if titles.len() == 1 {
        return ("New chapters available".to_string(), titles[0].clone());
    }

    let shown = titles.len().min(8);
    let mut body = titles[..shown]
        .iter()
        .map(|t| format!("• {t}"))
        .collect::<Vec<_>>()
        .join("\n");
    if titles.len() > 8 {
        body.push_str(&format!("\n…and {} more", titles.len() - 8));
    }
    (format!("{} manhwa updated", titles.len()), body)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_missing_server_turns_desktop_notifications_off() {
        assert!(no_notification_server(
            "org.freedesktop.DBus.Error.ServiceUnknown: The name org.freedesktop.Notifications was not provided by any .service files"
        ));
        assert!(!no_notification_server(
            "org.freedesktop.DBus.Error.NoReply: Did not receive a reply"
        ));
    }

    use super::*;

    #[test]
    fn empty_slice_is_noop() {
        // Must not panic; no assertion on side effects
        send_grouped(&[]);
    }

    #[test]
    fn summary_body_single_title() {
        let (s, b) = build_summary_body(&["Solo Leveling".to_string()]);
        assert_eq!(s, "New chapters available");
        assert_eq!(b, "Solo Leveling");
    }

    #[test]
    fn summary_body_multiple_titles() {
        let titles = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let (s, b) = build_summary_body(&titles);
        assert_eq!(s, "3 manhwa updated");
        assert_eq!(b, "• A\n• B\n• C");
    }

    #[test]
    fn summary_body_truncates_past_eight() {
        let titles: Vec<String> = (1..=10).map(|n| format!("T{n}")).collect();
        let (s, b) = build_summary_body(&titles);
        assert_eq!(s, "10 manhwa updated");
        assert!(b.ends_with("…and 2 more"));
        assert_eq!(b.matches('•').count(), 8);
    }

    #[test]
    fn click_opens_the_series_or_the_library() {
        assert_eq!(click_url(&[]), None);
        assert_eq!(click_url(&[42]).as_deref(), Some("mrmphone://series/42"));
        assert_eq!(click_url(&[1, 2]).as_deref(), Some("mrmphone://library"));
    }

    fn notif(ntfy: Option<crate::config::NtfyConfig>) -> NotificationsConfig {
        NotificationsConfig {
            enabled: true,
            poll_interval_minutes: 30,
            ntfy,
        }
    }

    #[cfg(feature = "ntfy")]
    fn ntfy_cfg(enabled: bool) -> crate::config::NtfyConfig {
        crate::config::NtfyConfig {
            enabled,
            server: "https://ntfy.example".into(),
            topic: "t".into(),
            priority: None,
            auth_token: None,
        }
    }

    #[test]
    fn can_push_false_without_ntfy_block() {
        assert!(!can_push(&notif(None)));
    }

    #[cfg(not(feature = "ntfy"))]
    #[test]
    fn can_push_false_when_feature_off() {
        // Struct literal impossible without the feature's field use; parse instead.
        let n: NotificationsConfig =
            toml::from_str("enabled = true\npoll_interval_minutes = 30\n[ntfy]\ntopic = \"t\"\n")
                .unwrap();
        assert!(n.ntfy.is_some());
        assert!(!can_push(&n));
    }

    #[cfg(feature = "ntfy")]
    #[test]
    fn can_push_follows_enabled_block() {
        assert!(can_push(&notif(Some(ntfy_cfg(true)))));
        assert!(!can_push(&notif(Some(ntfy_cfg(false)))));
    }
}
