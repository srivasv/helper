//! Post-paste edit observation — feeds the app's "auto-learn corrected words".
//!
//! After `PasteText` lands, the app expects one `UpdateEditedText` request per
//! `pasteId` once the user has finished editing the dictated text; it diffs
//! `pastedText` against `editedText` itself and adds the changed words to the
//! dictionary. macOS/Windows read the field through AX/UIA; here we read it over
//! AT-SPI.
//!
//! Method: right after the paste, find the focused accessible, read its full text
//! and locate the pasted span (anchored on the caret). Remember the text before
//! and after that span, then poll the same field. The "edited text" is whatever
//! sits between those two anchors. Observation ends on focus loss, a quiet
//! period, a hard cap, or the next paste. If the field can't be read (no Text
//! interface, terminal, a11y off) nothing is sent — same as before this module.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use atspi::connection::AccessibilityConnection;
use atspi::proxy::accessible::ObjectRefExt;
use atspi::{Role, State};
use serde_json::{json, Value};

use super::atspi_focus::LAST_FOCUSED_WIDGET;
use super::atspi_sel::desktop_root;
use crate::proto;

/// Let the Ctrl+V land (and the toolkit emit its text update) before baselining.
const SETTLE: Duration = Duration::from_millis(300);
const BASELINE_TRIES: u32 = 4;
const POLL: Duration = Duration::from_millis(400);
/// Quiet time after the last observed change before we call the edit finished.
const IDLE_END: Duration = Duration::from_secs(15);
/// Never watch one paste longer than this.
const MAX_WATCH: Duration = Duration::from_secs(120);
const WALK_TIMEOUT: Duration = Duration::from_secs(8);
const DISCOVERY_QUERY_TIMEOUT: Duration = Duration::from_millis(100);
// Copilot Chat exposes its input 42 levels below the top-level window.
const WALK_DEPTH: usize = 64;
const WALK_NODES: usize = 6_000;
const MAX_REPORT_CHARS: usize = 8_000;

/// Bumped by every successful paste so superseded observations are discarded.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Start observing the field the paste just went into. Returns immediately.
pub fn watch(paste_id: String, pasted: String, tx: Sender<Value>) {
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if paste_id.is_empty() || pasted.trim().is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => return log::debug!("atspi_edit: runtime: {e}"),
        };
        match rt.block_on(until_cancelled(
            generation,
            &GENERATION,
            MAX_WATCH + WALK_TIMEOUT + SETTLE,
            run(&paste_id, &pasted, generation),
        )) {
            Some(Ok(Some((edited, reason)))) => {
                log::info!(
                    "atspi_edit: pasteId={paste_id} end={reason} changed={}",
                    edited != pasted
                );
                let payload = json!({ "payload": {
                    "pasteId": paste_id,
                    "pastedText": pasted,
                    "editedText": edited,
                    "contentObservationEndReason": reason,
                }});
                let report =
                    proto::request("UpdateEditedText", payload, &format!("edit-{paste_id}"));
                if GENERATION.load(Ordering::SeqCst) == generation && proto::encode(&report).is_ok()
                {
                    let _ = tx.send(report);
                }
            }
            Some(Err(e)) => log::debug!("atspi_edit: pasteId={paste_id} not observed: {e}"),
            _ => {}
        }
    });
}

/// `Ok(None)`: observation ended with nothing trustworthy to report.
async fn run(
    paste_id: &str,
    pasted: &str,
    generation: u64,
) -> Result<Option<(String, &'static str)>, String> {
    // GNOME/KWin identity providers do not start the AT-SPI focus tracker.
    let _ = atspi::connection::set_session_accessibility(true).await;
    let a11y = AccessibilityConnection::new()
        .await
        .map_err(|e| format!("a11y connect: {e}"))?;
    let conn = a11y.connection();

    // Prefer the widget the focus tracker last saw; fall back to walking the active window.
    let tracked = LAST_FOCUSED_WIDGET.lock().ok().and_then(|g| g.clone());
    let mut focused = None;
    if let Some(obj) = tracked {
        if let Ok(p) = obj.as_accessible_proxy(conn).await {
            if p.get_state()
                .await
                .map(|s| s.contains(State::Focused) && s.contains(State::Editable))
                .unwrap_or(false)
            {
                log::debug!("atspi_edit: using focus-event target");
                focused = Some(obj);
            }
        }
    }
    let focused = match focused {
        Some(f) => f,
        None => tokio::time::timeout(WALK_TIMEOUT, async {
            loop {
                if let Some(field) = find_focused_field(conn, None).await? {
                    break Ok::<_, String>(field);
                }
                // Toolkits register asynchronously when the a11y registry starts.
                tokio::time::sleep(POLL).await;
            }
        })
        .await
        .map_err(|_| "focus walk timed out".to_string())??,
    };
    log::debug!("atspi_edit: focused {}{}", focused.name, focused.path);
    let acc = focused
        .as_accessible_proxy(conn)
        .await
        .map_err(|e| format!("accessible: {e}"))?;
    if !observable_role(acc.get_role().await.ok()) {
        return Ok(None);
    }

    // The paste can land a beat after Ctrl+V (Chromium reads the clipboard async),
    // so retry the baseline for a while before giving up.
    tokio::time::sleep(SETTLE).await;
    let pasted_chars: Vec<char> = pasted.chars().collect();
    let mut found = None;
    for attempt in 0..BASELINE_TRIES {
        if let Ok(snapshot) = super::atspi_text::read(conn, &focused).await {
            if let Some(span) = baseline_span(&snapshot.chars, &pasted_chars, snapshot.caret) {
                found = Some((snapshot, span));
                break;
            }
        }
        if attempt + 1 < BASELINE_TRIES {
            tokio::time::sleep(POLL).await;
        }
    }
    let (snapshot, span) = found.ok_or("pasted text not found in field")?;
    let scope = snapshot.scope;
    let baseline = snapshot.chars;
    let before = baseline[..span.start].to_vec();
    let after = baseline[span.end..].to_vec();
    let observed = baseline[span].to_vec();
    log::debug!(
        "atspi_edit: pasteId={paste_id} observing (before={} after={})",
        before.len(),
        after.len()
    );

    let began = Instant::now();
    let mut last_change = Instant::now();
    let mut current = baseline;
    let mut failed_reads = 0;
    let reason = loop {
        tokio::time::sleep(POLL).await;
        if GENERATION.load(Ordering::SeqCst) != generation {
            return Ok(None);
        }
        let states = match acc.get_state().await {
            Ok(states) if !states.contains(State::Defunct) => states,
            _ => return Ok(None),
        };
        if !states.contains(State::Focused) {
            break "focus_changed";
        }
        let now = match super::atspi_text::read(conn, &focused).await {
            // Submission can leave focus in the same, now empty, composer.
            Ok(now) if now.placeholder => break "field_cleared",
            Ok(now) => {
                // shortcut: one Docs block; multi-block pastes need stable anchors.
                if now.scope != scope {
                    break "focus_changed";
                }
                now.chars
            }
            Err(e) => {
                log::debug!("atspi_edit: snapshot rejected: {e}");
                failed_reads += 1;
                if failed_reads >= 3 {
                    return Ok(None);
                }
                continue;
            }
        };
        failed_reads = 0;
        if now != current {
            current = now;
            last_change = Instant::now();
        }
        if last_change.elapsed() >= IDLE_END {
            break "idle_timeout";
        }
        if began.elapsed() >= MAX_WATCH {
            break "max_duration";
        }
    };

    Ok(edited_span(&current, &before, &after).map(|edited| {
        // Presentation-only omission must not become a reported correction.
        let edited = if edited.chars().eq(observed.iter().copied()) {
            pasted.to_owned()
        } else {
            edited
        };
        (edited, reason)
    }))
}

// A stalled provider must not retain a watcher after another paste or the cap.
async fn until_cancelled<T>(
    generation: u64,
    counter: &AtomicU64,
    budget: Duration,
    future: impl std::future::Future<Output = T>,
) -> Option<T> {
    let deadline = Instant::now() + budget;
    let mut future = std::pin::pin!(future);
    loop {
        if counter.load(Ordering::SeqCst) != generation || Instant::now() >= deadline {
            return None;
        }
        let wait = POLL.min(deadline.saturating_duration_since(Instant::now()));
        if let Ok(result) = tokio::time::timeout(wait, future.as_mut()).await {
            return (counter.load(Ordering::SeqCst) == generation).then_some(result);
        }
    }
}

fn edited_span(current: &[char], before: &[char], after: &[char]) -> Option<String> {
    if current.len() < before.len() + after.len()
        || !current.starts_with(before)
        || !current.ends_with(after)
    {
        return None;
    }
    let edited = &current[before.len()..current.len() - after.len()];
    if edited.len() > MAX_REPORT_CHARS {
        return None;
    }
    let edited: String = edited.iter().collect();
    (!edited.trim().is_empty()).then_some(edited)
}

// KWin captions omit the profile suffix exposed by Chrome accessibility.
pub(super) fn window_title_matches(native: &str, accessible: &str) -> bool {
    native == accessible
        || (native.ends_with(" - Google Chrome")
            && accessible
                .strip_prefix(native)
                .and_then(|suffix| suffix.strip_prefix(" - "))
                .is_some_and(|profile| !profile.is_empty()))
}

/// Locate the focused field, preferring active windows without requiring that flag.
/// Web content (Chromium/Electron) nests the field far deeper than the shared
/// shallow walk used for selection reads reaches, so this one gets a larger
/// depth/node budget — affordable because it runs off the paste path.
pub(super) async fn find_focused_field(
    conn: &zbus::Connection,
    window_title: Option<&str>,
) -> Result<Option<atspi::ObjectRef>, String> {
    let root = desktop_root(conn).await?;
    let mut windows = Vec::new();
    let mut exact_titles = true;
    for app in root.get_children().await.unwrap_or_default() {
        let Ok(app_proxy) = app.as_accessible_proxy(conn).await else {
            continue;
        };
        // Activate lazy Chromium accessibility without waiting on stalled providers.
        let _ = tokio::time::timeout(DISCOVERY_QUERY_TIMEOUT, app_proxy.get_attributes()).await;
        let Ok(Ok(children)) =
            tokio::time::timeout(DISCOVERY_QUERY_TIMEOUT, app_proxy.get_children()).await
        else {
            continue;
        };
        for win in children {
            let Ok(win_proxy) = win.as_accessible_proxy(conn).await else {
                continue;
            };
            if let Some(title) = window_title {
                let Ok(name) = win_proxy.name().await else {
                    continue;
                };
                if !window_title_matches(title, &name) {
                    continue;
                }
                exact_titles &= name == title;
            }
            let active = win_proxy
                .get_state()
                .await
                .map(|s| s.contains(State::Active))
                .unwrap_or(false);
            let _ = tokio::time::timeout(DISCOVERY_QUERY_TIMEOUT, win_proxy.get_attributes()).await;
            windows.push((active, win));
        }
    }
    if window_title.is_some() && windows.len() != 1 {
        // Electron can expose inactive companion windows with the same title.
        let same_app = windows
            .first()
            .is_some_and(|(_, first)| windows.iter().all(|(_, window)| window.name == first.name));
        if !exact_titles || !same_app {
            return Ok(None);
        }
        windows.retain(|(active, _)| *active);
        if windows.len() != 1 {
            return Ok(None);
        }
    }
    search_window_groups(conn, windows, WALK_NODES).await
}

async fn search_window_groups(
    conn: &zbus::Connection,
    windows: Vec<(bool, atspi::ObjectRef)>,
    mut budget: usize,
) -> Result<Option<atspi::ObjectRef>, String> {
    let (active, inactive): (Vec<_>, Vec<_>) = windows.into_iter().partition(|(active, _)| *active);
    // Chromium retains per-window Focused states even in inactive apps.
    // GTK/Qt fields can be focused without an Active parent window.
    for group in [active, inactive] {
        if let Some(field) = search_windows(
            conn,
            group.into_iter().map(|(_, win)| win).collect(),
            &mut budget,
        )
        .await?
        {
            return Ok(Some(field));
        }
    }
    Ok(None)
}

/// Visit one node per window per round so large desktop trees cannot starve apps.
async fn search_windows(
    conn: &zbus::Connection,
    windows: Vec<atspi::ObjectRef>,
    budget: &mut usize,
) -> Result<Option<atspi::ObjectRef>, String> {
    // Chromium can answer in one call instead of thousands of tree round-trips.
    if *budget > 0 {
        for window in &windows {
            if let Ok(Some(field)) =
                tokio::time::timeout(DISCOVERY_QUERY_TIMEOUT, collection_focus(conn, window)).await
            {
                return Ok(Some(field));
            }
        }
    }
    let mut walks: std::collections::VecDeque<_> =
        windows.into_iter().map(|win| vec![(win, 0usize)]).collect();
    while *budget > 0 {
        let Some(mut pending) = walks.pop_front() else {
            break;
        };
        let Some((obj, depth)) = pending.pop() else {
            continue;
        };
        *budget -= 1;
        if let Ok(proxy) = obj.as_accessible_proxy(conn).await {
            if let Ok(states) = proxy.get_state().await {
                if states.contains(State::Focused) && states.contains(State::Editable) {
                    return Ok(Some(obj));
                }
            }
            if depth < WALK_DEPTH {
                for child in proxy
                    .get_children()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .rev()
                {
                    pending.push((child, depth + 1));
                }
            }
        }
        if !pending.is_empty() {
            walks.push_back(pending);
        }
    }
    Ok(None)
}

async fn collection_focus(
    conn: &zbus::Connection,
    window: &atspi::ObjectRef,
) -> Option<atspi::ObjectRef> {
    use atspi::proxy::collection::CollectionProxy;
    use atspi::{MatchType, SortOrder};

    let proxy = CollectionProxy::builder(conn)
        .destination(window.name.clone())
        .ok()?
        .path(window.path.clone())
        .ok()?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .ok()?;
    let states = (State::Focused | State::Editable).bits();
    let states = [states as i32, (states >> 32) as i32];
    let rule: atspi::MatchArgs<'_> = (
        &states,
        MatchType::All,
        Default::default(),
        MatchType::All,
        &[],
        MatchType::All,
        &[],
        MatchType::All,
        false,
    );
    let field = proxy
        .get_matches(&rule, SortOrder::Canonical, 1, true)
        .await
        .ok()?
        .into_iter()
        .next()?;
    let states = field
        .as_accessible_proxy(conn)
        .await
        .ok()?
        .get_state()
        .await
        .ok()?;
    (states.contains(State::Focused) && states.contains(State::Editable)).then_some(field)
}

fn observable_role(role: Option<Role>) -> bool {
    matches!(role, Some(r) if r != Role::PasswordText && r != Role::Terminal)
}

/// Exact matches win. Only a unique field-ending phrase without a usable caret
/// may omit trailing ASCII spaces; never normalize newlines or interior text.
fn baseline_span(hay: &[char], pasted: &[char], caret: i32) -> Option<std::ops::Range<usize>> {
    if let Some(start) = locate(hay, pasted, caret) {
        return Some(start..start + pasted.len());
    }
    if caret >= 0 || pasted.is_empty() || hay.windows(pasted.len()).any(|s| s == pasted) {
        return None;
    }
    let end = pasted.iter().rposition(|c| *c != ' ')? + 1;
    if end == pasted.len() || pasted[..end].iter().all(|c| c.is_whitespace()) {
        return None;
    }
    let start = locate(hay, &pasted[..end], -1)?;
    (start + end == hay.len()).then_some(start..hay.len())
}

/// Char offset of `needle` in `hay`: the occurrence ending at the caret if the
/// toolkit reports one (a paste leaves the caret right after the text), otherwise
/// require a unique occurrence. Ambiguous text is not safe to auto-learn from.
fn locate(hay: &[char], needle: &[char], caret: i32) -> Option<usize> {
    let n = needle.len();
    if n == 0 || n > hay.len() {
        return None;
    }
    if caret >= 0 {
        let start = (caret as usize).checked_sub(n)?;
        return (hay.get(start..start + n) == Some(needle)).then_some(start);
    }
    let mut matches = hay
        .windows(n)
        .enumerate()
        .filter(|(_, span)| *span == needle);
    let (start, _) = matches.next()?;
    matches.next().is_none().then_some(start)
}

#[cfg(test)]
mod tests {
    use super::super::atspi_sel::descend_for_focus;
    use super::*;

    #[test]
    fn chrome_profile_suffix_preserves_native_window_matching() {
        let title = "A document - Google Docs - Google Chrome";
        assert!(window_title_matches(title, title));
        assert!(window_title_matches(
            title,
            &format!("{title} - Srivas (Work)")
        ));
        assert!(!window_title_matches(
            title,
            "Another document - Google Chrome - Work"
        ));
        assert!(!window_title_matches(title, &format!("{title} - ")));
        assert!(!window_title_matches("Editor", "Editor - another window"));
    }

    fn c(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    #[test]
    fn baseline_accepts_only_unique_field_ending_omitted_spaces() {
        assert_eq!(
            baseline_span(&c("before 日本 🦀"), &c("日本 🦀  "), -1),
            Some(7..11)
        );
        assert_eq!(baseline_span(&c("hi "), &c("hi "), 3), Some(0..3));
        assert_eq!(baseline_span(&c("hi hi "), &c("hi "), -1), None);
        assert_eq!(baseline_span(&c("hi, hi"), &c("hi "), -1), None);
        assert_eq!(baseline_span(&c("hi later"), &c("hi "), -1), Some(0..3));
        assert_eq!(baseline_span(&c("hi, later"), &c("hi "), -1), None);
        assert_eq!(baseline_span(&c("hi"), &c("hi "), 0), None);
        assert_eq!(baseline_span(&c("hi"), &c("hi "), 2), None);
        assert_eq!(baseline_span(&c("hi"), &c(" hi "), -1), None);
        assert_eq!(baseline_span(&c("hi"), &c("hi\n"), -1), None);
        assert_eq!(baseline_span(&c("hi"), &c("hi\t"), -1), None);
        assert_eq!(baseline_span(&c("hi"), &c("hi\u{a0}"), -1), None);
        assert_eq!(baseline_span(&c("a b"), &c("a  b "), -1), None);
        assert_eq!(baseline_span(&c("hi "), &c("hi  "), -1), None);
        assert_eq!(baseline_span(&c(""), &c(""), -1), None);
        assert_eq!(baseline_span(&c(""), &c("   "), -1), None);
        assert_eq!(baseline_span(&c("\n"), &c("\n "), -1), None);
    }

    #[test]
    fn shortened_baseline_keeps_anchors_in_character_offsets() {
        let baseline = c("before 日本 🦀");
        let span = baseline_span(&baseline, &c("日本 🦀 "), -1).unwrap();
        let before = &baseline[..span.start];
        let after = &baseline[span.end..];
        assert_eq!(
            edited_span(&c("before 日本語 🦀"), before, after),
            Some("日本語 🦀".into())
        );
        assert_eq!(edited_span(&c("changed 日本語 🦀"), before, after), None);
    }

    #[test]
    fn caret_anchor_beats_earlier_duplicate() {
        let hay = c("hi hi");
        assert_eq!(locate(&hay, &c("hi"), 5), Some(3));
        assert_eq!(locate(&hay, &c("hi"), 2), Some(0));
    }

    #[test]
    fn unique_occurrence_without_caret_and_misses() {
        assert_eq!(locate(&c("a b c"), &c("b"), -1), Some(2));
        assert_eq!(locate(&c("abc"), &c("x"), 3), None);
        assert_eq!(locate(&c("é日本 x"), &c("日本"), 3), Some(1));
    }

    #[test]
    fn skips_password_terminal_and_unknown_roles() {
        assert!(!observable_role(Some(Role::PasswordText)));
        assert!(!observable_role(Some(Role::Terminal)));
        assert!(!observable_role(None));
        assert!(observable_role(Some(Role::Entry)));
        assert!(observable_role(Some(Role::Text)));
    }

    #[test]
    fn ambiguous_or_mismatched_caret_is_not_guessed() {
        assert_eq!(locate(&c("hi hi"), &c("hi"), -1), None);
        assert_eq!(locate(&c("hi later"), &c("hi"), 8), None);
    }

    #[test]
    fn extracts_only_the_edited_span_with_intact_anchors() {
        assert_eq!(
            edited_span(&c("before 日本 after"), &c("before "), &c(" after")),
            Some("日本".into())
        );
        assert_eq!(
            edited_span(&c("changed word after"), &c("before "), &c(" after")),
            None
        );
        assert_eq!(
            edited_span(&c("before word changed"), &c("before "), &c(" after")),
            None
        );
        assert_eq!(
            edited_span(&c("short"), &c("long before"), &c("after")),
            None
        );
        assert_eq!(edited_span(&c("  "), &[], &[]), None);
        assert_eq!(
            edited_span(&vec!['x'; MAX_REPORT_CHARS + 1], &[], &[]),
            None
        );
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn stalled_observation_is_bounded() {
        let counter = AtomicU64::new(1);
        // Match watch()'s post-paste settle before sampling the focused field.
        std::thread::sleep(SETTLE);
        let result = runtime().block_on(until_cancelled(
            1,
            &counter,
            Duration::from_millis(5),
            std::future::pending::<()>(),
        ));
        assert_eq!(result, None);
    }

    #[test]
    fn superseded_observation_is_discarded_even_when_ready() {
        let counter = AtomicU64::new(1);
        // Match watch()'s post-paste settle before sampling the focused field.
        std::thread::sleep(SETTLE);
        let result = runtime().block_on(until_cancelled(
            1,
            &counter,
            Duration::from_secs(1),
            async {
                counter.store(2, Ordering::SeqCst);
                "stale edit"
            },
        ));
        assert_eq!(result, None);
        assert_eq!(
            runtime().block_on(until_cancelled(
                2,
                &counter,
                Duration::from_secs(1),
                async { "current edit" },
            )),
            Some("current edit")
        );
    }

    #[test]
    fn paste_without_an_id_still_cancels_previous_observation() {
        let previous = GENERATION.load(Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::channel();
        watch(String::new(), "next paste".into(), tx);
        assert_eq!(GENERATION.load(Ordering::SeqCst), previous + 1);
        assert!(rx.try_recv().is_err());
    }

    struct FocusFixture {
        editable: bool,
        children: Vec<atspi::ObjectRef>,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl FocusFixture {
        fn get_state(&self) -> atspi::StateSet {
            let mut states = atspi::StateSet::from(State::Focused);
            if self.editable {
                states.insert(State::Editable);
            }
            states
        }

        fn get_children(&self) -> Vec<atspi::ObjectRef> {
            self.children.clone()
        }
    }

    type OwnedMatchArgs = (
        Vec<i32>,
        atspi::MatchType,
        std::collections::HashMap<String, String>,
        atspi::MatchType,
        Vec<i32>,
        atspi::MatchType,
        Vec<String>,
        atspi::MatchType,
        bool,
    );

    struct FocusCollection(atspi::ObjectRef, Duration);

    #[zbus::interface(name = "org.a11y.atspi.Collection")]
    impl FocusCollection {
        async fn get_matches(
            &self,
            rule: OwnedMatchArgs,
            sort: atspi::SortOrder,
            count: i32,
            traverse: bool,
        ) -> Vec<atspi::ObjectRef> {
            let states = (State::Focused | State::Editable).bits();
            assert_eq!(rule.0, &[states as i32, (states >> 32) as i32]);
            assert_eq!(rule.1, atspi::MatchType::All);
            assert_eq!(sort, atspi::SortOrder::Canonical);
            assert_eq!(count, 1);
            assert!(traverse);
            tokio::time::sleep(self.1).await;
            vec![self.0.clone()]
        }
    }

    struct DiscoveryFixture {
        children: Vec<atspi::ObjectRef>,
        stall_queries: bool,
    }

    #[zbus::interface(name = "org.a11y.atspi.Accessible")]
    impl DiscoveryFixture {
        #[zbus(property)]
        fn name(&self) -> &str {
            "Composer"
        }

        fn get_state(&self) -> atspi::StateSet {
            State::Active.into()
        }

        async fn get_children(&self) -> Vec<atspi::ObjectRef> {
            if self.stall_queries && self.children.is_empty() {
                std::future::pending().await
            } else {
                self.children.clone()
            }
        }

        async fn get_attributes(&self) -> std::collections::HashMap<String, String> {
            if self.stall_queries {
                std::future::pending().await
            } else {
                std::collections::HashMap::new()
            }
        }
    }

    async fn check_stalled_activation(
        server: &zbus::Connection,
        client: &zbus::Connection,
        field: &atspi::ObjectRef,
    ) {
        server
            .request_name("org.a11y.atspi.Registry")
            .await
            .unwrap();
        let object = |path: &str| atspi::ObjectRef {
            name: field.name.clone(),
            path: path.try_into().unwrap(),
        };
        let stalled_app = object("/stalled_application");
        let app = object("/composer_application");
        let window = object("/composer_window");
        for (path, children, stall_queries) in [
            (
                "/org/a11y/atspi/accessible/root",
                vec![stalled_app, app],
                false,
            ),
            ("/stalled_application", vec![], true),
            ("/composer_application", vec![window], false),
            ("/composer_window", vec![field.clone()], true),
        ] {
            server
                .object_server()
                .at(
                    path,
                    DiscoveryFixture {
                        children,
                        stall_queries,
                    },
                )
                .await
                .unwrap();
        }
        let found = tokio::time::timeout(
            Duration::from_secs(1),
            find_focused_field(client, Some("Composer")),
        )
        .await
        .expect("optional activation calls must not block focused-editor discovery")
        .unwrap();
        assert_eq!(found.as_ref(), Some(field));
    }

    async fn check_noneditable_focus() {
        let server = zbus::Connection::session().await.unwrap();
        let client = zbus::Connection::session().await.unwrap();
        let child = atspi::ObjectRef {
            name: server.unique_name().unwrap().clone(),
            path: "/fixture/child".try_into().unwrap(),
        };
        let parent = atspi::ObjectRef {
            name: child.name.clone(),
            path: "/fixture/parent".try_into().unwrap(),
        };
        server
            .object_server()
            .at(
                child.path.clone(),
                FocusFixture {
                    editable: true,
                    children: vec![],
                },
            )
            .await
            .unwrap();
        server
            .object_server()
            .at(
                parent.path.clone(),
                FocusFixture {
                    editable: false,
                    children: vec![child.clone()],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            search_windows(&client, vec![parent.clone()], &mut 10)
                .await
                .unwrap(),
            Some(child.clone())
        );
        let distractor = atspi::ObjectRef {
            name: child.name.clone(),
            path: "/fixture/distractor".try_into().unwrap(),
        };
        server
            .object_server()
            .at(
                distractor.path.clone(),
                FocusFixture {
                    editable: false,
                    children: vec![parent.clone(); 20],
                },
            )
            .await
            .unwrap();
        assert_eq!(
            search_windows(&client, vec![distractor, child.clone()], &mut 2)
                .await
                .unwrap(),
            Some(child.clone())
        );
        // Selection reads must still support focused, read-only widgets.
        assert_eq!(
            descend_for_focus(&client, &parent, 0, 8, &mut 10).await,
            Some(parent)
        );
    }

    #[test]
    #[ignore = "requires a private dbus-run-session"]
    fn focus_discovery_boundaries() {
        assert_eq!(
            std::env::var("WISPR_EDIT_TEST_ISOLATED").as_deref(),
            Ok("1")
        );
        runtime().block_on(async {
            let server = zbus::Connection::session().await.unwrap();
            let client = zbus::Connection::session().await.unwrap();
            let object = |path: String| atspi::ObjectRef {
                name: server.unique_name().unwrap().clone(),
                path: path.try_into().unwrap(),
            };
            // Copilot's input is 42 levels below its top-level window.
            let nodes: Vec<_> = (0..=42).map(|i| object(format!("/deep/n{i}"))).collect();
            for (i, node) in nodes.iter().enumerate() {
                server
                    .object_server()
                    .at(
                        node.path.clone(),
                        FocusFixture {
                            editable: i == 42,
                            children: nodes.get(i + 1).cloned().into_iter().collect(),
                        },
                    )
                    .await
                    .unwrap();
            }
            let target = nodes[42].clone();
            check_stalled_activation(&server, &client, &target).await;
            assert_eq!(
                search_windows(&client, vec![nodes[0].clone()], &mut 100)
                    .await
                    .unwrap(),
                Some(target.clone()),
                "deep Copilot field was missed"
            );
            let stale = object("/inactive".into());
            server
                .object_server()
                .at(
                    stale.path.clone(),
                    FocusFixture {
                        editable: true,
                        children: vec![],
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                search_window_groups(
                    &client,
                    vec![(false, stale.clone()), (true, nodes[0].clone())],
                    100
                )
                .await
                .unwrap(),
                Some(target.clone()),
                "inactive stale focus won over active editor"
            );
            assert_eq!(
                search_window_groups(&client, vec![(false, nodes[0].clone())], 100)
                    .await
                    .unwrap(),
                Some(target),
                "toolkits without Active must still work"
            );
            assert_eq!(
                search_window_groups(&client, vec![(true, nodes[0].clone()), (false, stale)], 5)
                    .await
                    .unwrap(),
                None,
                "groups must share the node budget"
            );
            let too_deep = object("/beyond".into());
            let mut child = too_deep.clone();
            server
                .object_server()
                .at(
                    child.path.clone(),
                    FocusFixture {
                        editable: true,
                        children: vec![],
                    },
                )
                .await
                .unwrap();
            for i in 0..=WALK_DEPTH {
                let parent = object(format!("/limit/n{i}"));
                server
                    .object_server()
                    .at(
                        parent.path.clone(),
                        FocusFixture {
                            editable: false,
                            children: vec![child],
                        },
                    )
                    .await
                    .unwrap();
                child = parent;
            }
            assert_eq!(
                search_windows(&client, vec![child], &mut 1000)
                    .await
                    .unwrap(),
                None,
                "depth limit must remain enforced"
            );
            // Collection avoids exhausting the walk budget before a deep editor.
            server
                .object_server()
                .at(
                    nodes[0].path.clone(),
                    FocusCollection(nodes[42].clone(), Duration::ZERO),
                )
                .await
                .unwrap();
            assert_eq!(
                search_window_groups(&client, vec![(true, nodes[0].clone())], 5)
                    .await
                    .unwrap(),
                Some(nodes[42].clone()),
                "focused field query must bypass the slow tree walk"
            );
            let collection = server
                .object_server()
                .interface::<_, FocusCollection>(nodes[0].path.clone())
                .await
                .unwrap();
            collection.get_mut().await.0 = nodes[0].clone();
            assert!(
                collection_focus(&client, &nodes[0]).await.is_none(),
                "a noneditable collection result must not be accepted"
            );
            collection.get_mut().await.1 = Duration::from_millis(200);
            assert_eq!(
                search_windows(&client, vec![nodes[0].clone()], &mut 100)
                    .await
                    .unwrap(),
                Some(nodes[42].clone()),
                "a stalled collection must fall back to the bounded walk"
            );
        });
    }

    #[test]
    #[ignore = "requires edit_observation_test.py's isolated toolkit fixture"]
    fn toolkit_edit_observation() {
        assert_eq!(
            std::env::var("WISPR_EDIT_TEST_ISOLATED").as_deref(),
            Ok("1")
        );
        let _ = env_logger::try_init();
        runtime().block_on(check_noneditable_focus());
        let _tracker = if std::env::var("WISPR_TEST_FOCUS_EVENTS").as_deref() == Ok("1") {
            let tracker = super::super::atspi_focus::start().unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            while LAST_FOCUSED_WIDGET.lock().unwrap().is_none() {
                assert!(Instant::now() < deadline, "No field focus event received");
                std::thread::sleep(Duration::from_millis(20));
            }
            Some(tracker)
        } else {
            None
        };

        let generation = GENERATION.load(Ordering::SeqCst);
        // Match watch()'s post-paste settle before sampling the focused field.
        std::thread::sleep(SETTLE);
        let result = runtime().block_on(until_cancelled(
            generation,
            &GENERATION,
            Duration::from_secs(25),
            run(
                "toolkit-regression",
                &std::env::var("WISPR_TEST_PASTED").unwrap_or_else(|_| "hello wisper world".into()),
                generation,
            ),
        ));
        let result = result.expect("observer timed out");
        if std::env::var("WISPR_TEST_CASE").as_deref() == Ok("composer_submit") {
            runtime().block_on(async {
                let bus = AccessibilityConnection::new().await.unwrap();
                let conn = bus.connection();
                let field = find_focused_field(conn, None).await.unwrap().unwrap();
                let context = super::super::atspi_text::context(conn, &field)
                    .await
                    .unwrap();
                assert!(context.contents.is_empty());
            });
        }
        if std::env::var("WISPR_TEST_REJECT").as_deref() == Ok("1") {
            assert!(
                !matches!(result, Ok(Some(_))),
                "unsafe observation: {result:?}"
            );
        } else {
            assert_eq!(
                result.unwrap(),
                Some((
                    std::env::var("WISPR_TEST_EDITED")
                        .unwrap_or_else(|_| "hello whisper world".into()),
                    if std::env::var("WISPR_TEST_CASE").as_deref() == Ok("composer_submit") {
                        "field_cleared"
                    } else if std::env::var("WISPR_TEST_CASE").as_deref() == Ok("docs_table") {
                        "idle_timeout"
                    } else {
                        "focus_changed"
                    }
                ))
            );
        }
    }
}
