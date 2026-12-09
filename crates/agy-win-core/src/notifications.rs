use crate::uia::{UiaContext, UiaElem, CT_BUTTON, CT_GROUP, CT_LISTITEM, CT_TEXT};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct WinRtNotification {
    pub id: u32,
    pub app: String,
    pub title: String,
    pub body: String,
}

#[derive(Clone)]
pub struct NotificationCard {
    pub element: UiaElem,
    pub app: String,
    pub title: String,
    pub body: String,
    pub dismiss: Option<UiaElem>,
    pub actions: Vec<UiaElem>,
}

impl NotificationCard {
    pub fn identity(&self) -> String {
        format!("{}\u{001f}{}\u{001f}{}", self.app, self.title, self.body)
    }
}

#[derive(Clone)]
pub struct NotificationAppGroup {
    pub app: String,
    pub dismiss: UiaElem,
}

#[derive(Clone)]
pub struct NotificationScan {
    pub cards: Vec<NotificationCard>,
    pub groups: Vec<NotificationAppGroup>,
    pub complete: bool,
    pub recognized: bool,
}

/// Queries WinRT `UserNotificationListener::Current()` for active toast notifications,
/// matching `NotificationReader.TryReadWinRt`.
pub fn try_read_winrt() -> (String, Vec<WinRtNotification>) {
    crate::sta::pin_process_com_mta_usage();
    use windows::UI::Notifications::Management::{
        UserNotificationListener, UserNotificationListenerAccessStatus,
    };
    use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};

    let run = || -> Result<(String, Vec<WinRtNotification>), windows::core::Error> {
        let listener = UserNotificationListener::Current()?;
        let access = listener.GetAccessStatus()?;
        let status_name = if access == UserNotificationListenerAccessStatus::Allowed {
            "allowed"
        } else if access == UserNotificationListenerAccessStatus::Denied {
            "denied"
        } else {
            "unspecified"
        };
        if access != UserNotificationListenerAccessStatus::Allowed {
            return Ok((status_name.to_string(), Vec::new()));
        }

        let op = listener.GetNotificationsAsync(NotificationKinds::Toast)?;
        let list = op.get()?;
        let count = list.Size().unwrap_or(0);
        let generic_key = KnownNotificationBindings::ToastGeneric()?;
        let mut out = Vec::with_capacity(count as usize);

        for i in 0..count {
            let Ok(note) = list.GetAt(i) else {
                continue;
            };
            let id = note.Id().unwrap_or(0);
            let app = note
                .AppInfo()
                .and_then(|ai| ai.DisplayInfo())
                .and_then(|di| di.DisplayName())
                .map(|s| s.to_string())
                .unwrap_or_default();

            let mut texts = Vec::new();
            if let Ok(notif) = note.Notification() {
                if let Ok(visual) = notif.Visual() {
                    if let Ok(binding) = visual.GetBinding(&generic_key) {
                        if let Ok(elems) = binding.GetTextElements() {
                            let tcount = elems.Size().unwrap_or(0);
                            for ti in 0..tcount {
                                if let Ok(te) = elems.GetAt(ti) {
                                    if let Ok(txt) = te.Text() {
                                        let s = txt.to_string();
                                        if !s.trim().is_empty() {
                                            texts.push(s);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let title = texts.first().cloned().unwrap_or_default();
            let body = if texts.len() > 1 {
                texts[1..].join("\n")
            } else {
                String::new()
            };
            out.push(WinRtNotification {
                id,
                app,
                title,
                body,
            });
        }

        Ok((status_name.to_string(), out))
    };

    run().unwrap_or_else(|_| ("unavailable".to_string(), Vec::new()))
}

#[derive(Clone)]
struct ScannedNode {
    element: UiaElem,
    id: String,
    name: String,
    card: Option<String>,
    in_button: bool,
    groups: Vec<String>,
    control_type: i32,
    enabled: bool,
    dismiss_runtime: Option<String>,
}

/// Exact port of `NotificationReader.Read(AutomationElement root)` over the Windows Action Center UIA tree.
pub fn read_notification_center(ctx: &UiaContext, root: &UiaElem) -> NotificationScan {
    let timer = Instant::now();
    let Ok(cached_root) = root.build_updated_cache(ctx) else {
        return NotificationScan {
            cards: Vec::new(),
            groups: Vec::new(),
            complete: false,
            recognized: false,
        };
    };

    type ScanQueueItem = (UiaElem, usize, Option<String>, bool, bool, Vec<String>);
    let mut queue: VecDeque<ScanQueueItem> = VecDeque::new();
    let mut nodes: Vec<ScannedNode> = Vec::new();
    let mut rows: Vec<(String, UiaElem)> = Vec::new();
    let mut row_seen: HashSet<String> = HashSet::new();
    let mut row_groups: HashMap<String, Vec<String>> = HashMap::new();
    let mut complete = true;
    let mut recognized = false;

    queue.push_back((cached_root, 0, None, false, false, Vec::new()));

    while let Some((element, depth, mut row, mut in_list, mut in_button, mut groups)) =
        queue.pop_front()
    {
        if nodes.len() >= 600 || timer.elapsed() >= Duration::from_millis(2000) {
            complete = false;
            break;
        }
        let Ok(snap) = element.read_cached() else {
            complete = false;
            continue;
        };
        if snap.automation_id == "MainListView" {
            recognized = true;
            in_list = true;
        }
        if row.is_none() && snap.control_type_id == CT_GROUP {
            groups.push(snap.runtime_id.clone());
        }
        if in_list && snap.control_type_id == CT_LISTITEM {
            let rid = snap.runtime_id.clone();
            row = Some(rid.clone());
            if row_seen.insert(rid.clone()) {
                rows.push((rid.clone(), element.clone()));
            } else if let Some(existing) = rows.iter_mut().find(|(k, _)| k == &rid) {
                existing.1 = element.clone();
            }
            row_groups.insert(rid, groups.clone());
        }
        in_button |= snap.control_type_id == CT_BUTTON;
        let id = snap.automation_id.clone();
        let dismiss_runtime = if id == "DismissButton" {
            Some(snap.runtime_id.clone())
        } else {
            None
        };
        nodes.push(ScannedNode {
            element: element.clone(),
            id,
            name: snap.name,
            card: row.clone(),
            in_button,
            groups: groups.clone(),
            control_type: snap.control_type_id,
            enabled: snap.is_enabled,
            dismiss_runtime,
        });

        let child_res = ctx.first_child_cached(&element);
        let mut child_opt = match child_res {
            Ok(c) => c,
            Err(_) => {
                complete = false;
                continue;
            }
        };
        if depth >= 20 {
            if child_opt.is_some() {
                complete = false;
            }
            continue;
        }
        let mut count = 0usize;
        while let Some(child) = child_opt {
            if count >= 600
                || nodes.len() + queue.len() >= 600
                || timer.elapsed() >= Duration::from_millis(2000)
            {
                complete = false;
                break;
            }
            queue.push_back((
                child.clone(),
                depth + 1,
                row.clone(),
                in_list,
                in_button,
                groups.clone(),
            ));
            count += 1;
            match ctx.next_sibling_cached(&child) {
                Ok(next) => child_opt = next,
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
    }

    let mut cards = Vec::new();
    for (key, row_elem) in rows {
        let descendants: Vec<&ScannedNode> = nodes
            .iter()
            .filter(|n| n.card.as_deref() == Some(key.as_str()))
            .collect();
        let titles: Vec<&&ScannedNode> = descendants.iter().filter(|n| n.id == "Title").collect();
        let dismisses: Vec<&&ScannedNode> = descendants
            .iter()
            .filter(|n| n.id == "DismissButton")
            .collect();
        if titles.len() != 1 || dismisses.len() != 1 {
            continue;
        }

        let mut attribution = descendants
            .iter()
            .find(|n| n.id == "Attribution")
            .map(|n| n.name.clone())
            .unwrap_or_default();

        if let Some(rg) = row_groups.get(&key) {
            for grp in rg.iter().rev() {
                let mut labels: Vec<String> = Vec::new();
                for n in &nodes {
                    if n.card.is_none()
                        && n.id == "Title"
                        && n.groups.contains(grp)
                        && !labels.contains(&n.name)
                    {
                        labels.push(n.name.clone());
                    }
                }
                if labels.len() == 1 {
                    attribution = labels.into_iter().next().unwrap_or_default();
                    break;
                }
            }
        }

        let mut body_parts: Vec<String> = Vec::new();
        for n in &descendants {
            if !n.in_button
                && !matches!(
                    n.id.as_str(),
                    "Title" | "Attribution" | "DismissButton" | "TimeStamp"
                )
                && n.control_type == CT_TEXT
                && !n.name.trim().is_empty()
                && !body_parts.contains(&n.name)
            {
                body_parts.push(n.name.clone());
            }
        }
        let body = body_parts.join("\n");

        if titles[0].name.len() > 12000 || attribution.len() > 2000 || body.len() > 12000 {
            complete = false;
            continue;
        }

        let actions: Vec<UiaElem> = descendants
            .iter()
            .filter(|n| {
                !matches!(
                    n.id.as_str(),
                    "DismissButton" | "SettingsButton" | "ExpandButton" | "SeeMoreLessButton"
                ) && n.control_type == CT_BUTTON
                    && n.enabled
            })
            .map(|n| n.element.clone())
            .collect();

        cards.push(NotificationCard {
            element: row_elem,
            app: attribution,
            title: titles[0].name.clone(),
            body,
            dismiss: Some(dismisses[0].element.clone()),
            actions,
        });
    }

    let mut group_keys: Vec<(String, usize)> = Vec::new();
    let mut group_seen = HashSet::new();
    for n in nodes.iter().filter(|n| n.card.is_none()) {
        for g in &n.groups {
            if group_seen.insert(g.clone()) {
                let depth_len = nodes
                    .iter()
                    .find(|cand| cand.groups.contains(g))
                    .map(|cand| cand.groups.len())
                    .unwrap_or(0);
                group_keys.push((g.clone(), depth_len));
            }
        }
    }
    group_keys.sort_by_key(|a| std::cmp::Reverse(a.1));

    let mut app_groups = Vec::new();
    let mut known_dismiss = HashSet::new();
    for (group_key, _) in group_keys {
        let group_nodes: Vec<&ScannedNode> = nodes
            .iter()
            .filter(|n| n.card.is_none() && n.groups.contains(&group_key))
            .collect();
        let mut titles: Vec<String> = Vec::new();
        for n in &group_nodes {
            if n.id == "Title" && !titles.contains(&n.name) {
                titles.push(n.name.clone());
            }
        }
        let dismisses: Vec<&&ScannedNode> = group_nodes
            .iter()
            .filter(|n| n.id == "DismissButton" && n.control_type == CT_BUTTON)
            .collect();
        if titles.len() != 1 || dismisses.len() != 1 {
            continue;
        }
        if titles[0].len() > 2000 {
            complete = false;
            continue;
        }
        if let Some(rt) = &dismisses[0].dismiss_runtime {
            if known_dismiss.insert(rt.clone()) {
                app_groups.push(NotificationAppGroup {
                    app: titles.into_iter().next().unwrap_or_default(),
                    dismiss: dismisses[0].element.clone(),
                });
            }
        }
    }

    NotificationScan {
        cards,
        groups: app_groups,
        complete,
        recognized,
    }
}
