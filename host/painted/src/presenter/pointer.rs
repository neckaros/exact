//! `pointerdown`, `pointerup` and `pointermove` (LLP 1005 §3; LLP 1056 §3
//! stage 3): DOM's events beside the contact, which they never take from.
//! The down and the up bubble (Charlie, 2026-10-15): every enabled node
//! from the press up that hears either holds the pointer until it lifts or is cancelled, innermost first, and the innermost hearing any of the
//! three also hears its moves; a free pointer's moves go to the innermost
//! node under it that hears them. Each carries the
//! `PointerEvent` record from the node's content box. The pointer is a mouse
//! (evdev, VNC, the agent: id 1) unless the device's shell says what touched
//! the screen ([`Presenter::set_pointer_kind`]: Android's reader names a
//! finger or a pen with each touch, id 2 as on iOS); DOM's 0.5 of pressure
//! while down either way. A wheel over a node is DOM's `wheel` first (studio
//! diary R3).
use super::*;
use exact_runner::PointerEvent;

/// What the pointer is: DOM's `pointerType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PointerKind {
    /// A mouse: it hovers, and a focus it gives shows its ring.
    #[default]
    Mouse,
    /// A finger on the screen.
    Touch,
    /// A stylus on the screen.
    Pen,
}

impl PointerKind {
    /// DOM's keyword.
    fn label(self) -> &'static str {
        match self {
            PointerKind::Mouse => "mouse",
            PointerKind::Touch => "touch",
            PointerKind::Pen => "pen",
        }
    }
}

/// One active non-primary finger tracked for `pointer*` observers (#3002).
pub(super) struct Finger {
    id: u32,
    kind: PointerKind,
    #[cfg(any(target_os = "android", test))]
    held: exact_kernel::NodeKey,
    path: Vec<exact_kernel::NodeKey>,
    at: (f32, f32),
}

/// Presenter-scoped touch ID counter and secondary multi-touch contacts (LLP 1005 §Events, #3002).
pub(super) struct Contacts {
    next_id: u32,
    primary_id: u32,
    primary_kind: PointerKind,
    pub(super) fingers: BTreeMap<i32, Finger>,
}

impl Default for Contacts {
    fn default() -> Self {
        Self {
            next_id: 1,
            primary_id: 1,
            primary_kind: PointerKind::Mouse,
            fingers: BTreeMap::new(),
        }
    }
}

impl Contacts {
    fn issue(&mut self) -> u32 {
        self.next_id = self.next_id.saturating_add(1).max(2);
        self.next_id
    }
}

#[cfg(target_os = "android")]
pub(crate) fn has_primary<D: DataSource>(p: &Presenter<D>) -> bool {
    p.pointer_held.is_some()
}

fn record_at(
    offset: (f32, f32),
    (x, y): (f32, f32),
    (button, buttons): (i8, u8),
    (kind, id): (PointerKind, u32),
    held: exact_runner::KeyModifiers,
) -> Option<PointerEvent> {
    let label = kind.label();
    let mut record = PointerEvent::parse(&format!(
        "{},{},{button},{},{},{label},{id},{x},{y}",
        offset.0,
        offset.1,
        buttons,
        if buttons != 0 { 0.5 } else { 0.0 }
    ))?;
    // The modifiers held (gallery F20), as a `MouseEvent` has them.
    record.held = held;
    Some(record)
}

fn record_for<D: DataSource>(
    p: &mut Presenter<D>,
    view: ViewId,
    (x, y): (f32, f32),
    button: i8,
    buttons: u8,
    kind: PointerKind,
    id: u32,
) -> Option<PointerEvent> {
    let (ox, oy, _, _) = p.rect_of(view)?;
    let kernel = p.host.kernel();
    let (left, top, _, _) = exact_kernel::svg::scene::content_box(kernel, &kernel.node(view)?);
    let held = p.modifiers();
    record_at(
        (x - ox - left, y - oy - top),
        (x, y),
        (button, buttons),
        (kind, id),
        held,
    )
}

fn finish_finger<D: DataSource>(
    p: &mut Presenter<D>,
    entry: Finger,
    at: (f32, f32),
    lifted: bool,
    now_ms: f64,
) {
    let outer = std::mem::replace(&mut p.pointer_walking, true);
    p.stopped();
    for key in entry.path {
        let Some(view) = p.host.kernel().node_by_key(key).map(|n| n.id) else {
            continue;
        };
        let button = if lifted { 0 } else { -1 };
        let Some(record) = record_for(p, view, at, button, 0, entry.kind, entry.id) else {
            continue;
        };
        let (kind, event) = if lifted {
            (EventKind::Pointerup, Event::Pointerup(record))
        } else {
            (EventKind::Pointercancel, Event::Pointercancel(record))
        };
        if let Some(error) = p.pointer_dispatch(view, kind, event, now_ms) {
            p.host.log(error);
        }
        if p.stopped() {
            break;
        }
    }
    p.walked(outer);
}

/// Secondary finger input for `pointerdown`/`pointermove`/`pointerup`/`pointercancel` (LLP 1005 §Events, #3002).
#[cfg(any(target_os = "android", test))]
pub(crate) fn finger<D: DataSource>(
    p: &mut Presenter<D>,
    android_id: i32,
    action: i32,
    x: f32,
    y: f32,
    kind: PointerKind,
    now_ms: f64,
) -> bool {
    match action {
        0 => {
            if let Some(stale) = p.pointers.fingers.remove(&android_id) {
                let at = stale.at;
                finish_finger(p, stale, at, false, now_ms);
            }
            let hit = p.hit(x, y);
            p.hold_input(hit);
            let Some(held) = hit.and_then(|h| p.pointer_node(h, &KINDS)) else {
                return false;
            };
            let mut path = Vec::new();
            let mut at = Some(held);
            while let Some(view) = at.and_then(|n| p.pointer_node(n, &KINDS[..3])) {
                path.push(view);
                at = p.listener_parent(p.host.kernel(), view);
            }
            let kernel = p.host.kernel();
            let Some(held_key) = kernel.node(held).map(|n| n.key) else {
                return false;
            };
            let path_keys: Vec<_> = path
                .iter()
                .filter_map(|&v| kernel.node(v).map(|n| n.key))
                .collect();
            let id = if kind == PointerKind::Mouse {
                1
            } else {
                p.pointers.issue()
            };
            p.pointers.fingers.insert(
                android_id,
                Finger {
                    id,
                    kind,
                    held: held_key,
                    path: path_keys.clone(),
                    at: (x, y),
                },
            );
            let outer = std::mem::replace(&mut p.pointer_walking, true);
            p.stopped();
            for key in path_keys {
                let Some(node) = p.host.kernel().node_by_key(key) else {
                    continue;
                };
                if node.props.bool(PropId::Disabled) == Some(true) {
                    continue;
                }
                let view = node.id;
                let Some(record) = record_for(p, view, (x, y), 0, 1, kind, id) else {
                    continue;
                };
                if let Some(error) = p.pointer_dispatch(
                    view,
                    EventKind::Pointerdown,
                    Event::Pointerdown(record),
                    now_ms,
                ) {
                    p.host.log(error);
                }
                if p.stopped() {
                    break;
                }
            }
            p.walked(outer);
            true
        }
        2 => {
            let Some(entry) = p.pointers.fingers.get_mut(&android_id) else {
                return false;
            };
            entry.at = (x, y);
            let (held, kind, id) = (entry.held, entry.kind, entry.id);
            let Some(view) = p.host.kernel().node_by_key(held).map(|n| n.id) else {
                return true;
            };
            let Some(record) = record_for(p, view, (x, y), -1, 1, kind, id) else {
                return true;
            };
            if let Some(error) = p.pointer_dispatch(
                view,
                EventKind::Pointermove,
                Event::Pointermove(record),
                now_ms,
            ) {
                p.host.log(error);
            }
            true
        }
        1 | 3 => {
            let Some(entry) = p.pointers.fingers.remove(&android_id) else {
                return false;
            };
            finish_finger(p, entry, (x, y), action == 1, now_ms);
            true
        }
        _ => false,
    }
}

/// Cancel every active secondary pointer contact (scroll takeover or abandoned touch).
pub(super) fn cancel_all<D: DataSource>(p: &mut Presenter<D>, now_ms: f64) {
    let all = std::mem::take(&mut p.pointers.fingers);
    for (_, entry) in all {
        let at = entry.at;
        finish_finger(p, entry, at, false, now_ms);
    }
}

const KINDS: [EventKind; 4] = [
    EventKind::Pointerdown,
    EventKind::Pointerup,
    EventKind::Pointercancel,
    EventKind::Pointermove,
];

impl<D: DataSource> Presenter<D> {
    /// What the pointer is from now on (LLP 1115.001 D7.4): told by a shell
    /// that knows, with each contact. A finger or a pen touches the screen
    /// directly: it is reported as itself, hovers nothing ([`Presenter::direct`]),
    /// and leaves no focus ring on what it presses.
    pub fn set_pointer_kind(&mut self, kind: PointerKind) {
        self.pointer_kind = kind;
    }

    /// Whether the pointer touches the screen itself (a finger, a pen): it
    /// is nowhere between contacts, so nothing is hovered.
    pub(crate) fn direct(&self) -> bool {
        self.pointer_kind != PointerKind::Mouse
    }

    /// The innermost enabled node from `hit` up that hears one of `kinds`.
    /// A `wheel` is heard by a disabled box too, as by a `<div disabled>`
    /// in Chrome; only a disabled form control is out (review b5-b 4).
    pub(super) fn pointer_node(&self, hit: ViewId, kinds: &[EventKind]) -> Option<ViewId> {
        if self.host.route_visibility(hit).1 {
            return None;
        }
        let kernel = self.host.kernel();
        let mut at = Some(hit);
        while let Some(n) = at {
            let node = kernel.node(n)?;
            let hears = self.host.runner().handlers_of(n);
            let out = if kinds == [EventKind::Wheel] {
                crate::surfaces::controls::disabled_control(&node)
            } else {
                node.props.bool(PropId::Disabled) == Some(true)
            };
            if !out && kinds.iter().any(|k| hears.contains(k)) {
                return Some(n);
            }
            at = self.listener_parent(kernel, n);
        }
        None
    }

    fn primary_contact(&self) -> (PointerKind, u32) {
        if self.pointer_held.is_some() {
            (self.pointers.primary_kind, self.pointers.primary_id)
        } else {
            let id = if self.direct() {
                self.pointers.primary_id.max(2)
            } else {
                1
            };
            (self.pointer_kind, id)
        }
    }

    /// The record of a viewport point as `view` sees it, from its content
    /// box, and the viewport point itself (`clientX`, LLP 1094 D11): the
    /// button that changed (DOM's number, -1 for none) and those held.
    pub(super) fn pointer_record(
        &mut self,
        view: ViewId,
        x: f32,
        y: f32,
        button: i8,
        buttons: u8,
    ) -> Option<PointerEvent> {
        let (kind, id) = self.primary_contact();
        record_for(self, view, (x, y), button, buttons, kind, id)
    }

    /// Like [`Self::pointer_record`], but keeps the viewport point, contact
    /// and modifiers with `(0, 0)` offsets when `view` has no painted box
    /// (for instance a `visibility="hidden"` inline ancestor).
    pub(super) fn pointer_record_or_client(
        &mut self,
        view: ViewId,
        x: f32,
        y: f32,
        button: i8,
        buttons: u8,
    ) -> Option<PointerEvent> {
        let contact = self.primary_contact();
        record_for(self, view, (x, y), button, buttons, contact.0, contact.1).or_else(|| {
            record_at(
                (0.0, 0.0),
                (x, y),
                (button, buttons),
                contact,
                self.modifiers(),
            )
        })
    }

    pub(super) fn pointer_dispatch(
        &mut self,
        view: ViewId,
        kind: EventKind,
        event: Event,
        now_ms: f64,
    ) -> Option<String> {
        if !self.host.runner().handlers_of(view).contains(&kind) {
            return None;
        }
        self.host
            .dispatch_at(view, event, now_ms)
            .or(self.after_commit())
    }

    /// The button went down at a viewport point.
    pub(super) fn pointer_pressed(&mut self, x: f32, y: f32, now_ms: f64) -> Option<String> {
        self.pointer_pressed_with(x, y, 1, now_ms)
    }

    /// A button went down with no other held, any button, as in a browser
    /// (review b5-b 1): the innermost node hearing the pointer holds it,
    /// and its `pointerdown` bubbles to every node above that hears it.
    pub(crate) fn pointer_pressed_with(
        &mut self,
        x: f32,
        y: f32,
        buttons: u8,
        now_ms: f64,
    ) -> Option<String> {
        // A press on a held node lets its hold go (LLP 1122 D8).
        let hit = self.hit(x, y);
        self.hold_input(hit);
        let held = hit.and_then(|hit| self.pointer_node(hit, &KINDS))?;
        let mut path = Vec::new();
        let mut at = Some(held);
        while let Some(view) = at.and_then(|n| self.pointer_node(n, &KINDS[..3])) {
            path.push(view);
            at = self.listener_parent(self.host.kernel(), view);
        }
        let kernel = self.host.kernel();
        self.pointer_held = kernel.node(held).map(|n| n.key);
        self.pointer_path = path
            .iter()
            .filter_map(|&v| kernel.node(v).map(|n| n.key))
            .collect();
        self.pointer_buttons = buttons;
        let kind = self.pointer_kind;
        let id = if kind == PointerKind::Mouse {
            1
        } else {
            self.pointers.issue()
        };
        self.pointers.primary_kind = kind;
        self.pointers.primary_id = id;
        let mut error = None;
        let outer = std::mem::replace(&mut self.pointer_walking, true);
        self.stopped();
        for key in self.pointer_path.clone() {
            // A handler may remove or disable a node further up before its
            // turn, or stop this down; the up's path and the hold stay.
            let Some(node) = self.host.kernel().node_by_key(key) else {
                continue;
            };
            if node.props.bool(PropId::Disabled) == Some(true) {
                continue;
            }
            let view = node.id;
            let Some(record) =
                record_for(self, view, (x, y), dom_button(buttons), buttons, kind, id)
            else {
                continue;
            };
            let failed = self.pointer_dispatch(
                view,
                EventKind::Pointerdown,
                Event::Pointerdown(record),
                now_ms,
            );
            error = error.or(failed);
            if self.stopped() {
                break;
            }
        }
        self.walked(outer);
        error
    }

    /// Whether a handler run since `commands` held `from` called
    /// `preventDefault()`. Those calls are taken: the event that queued them
    /// has its answer. One an earlier event queued is not this event's, and
    /// stays for the loop's drain, which drops it.
    pub(super) fn prevented_since(&mut self, from: usize) -> bool {
        let tail = self.commands.split_off(from.min(self.commands.len()));
        let queued = self.commands.len() + tail.len();
        (self.commands).extend(tail.into_iter().filter(|c| c.name != "preventDefault"));
        self.commands.len() != queued
    }

    /// A walk ended: a contact one of its handlers retired is cancelled now.
    fn walked(&mut self, outer: bool) {
        self.pointer_walking = outer;
        self.retire_pointer();
    }

    /// Whether the dispatch just made called `stopPropagation()`, which ends
    /// this event's bubbling there, as the DOM's does; the command is the
    /// event's, never one for the host to run.
    fn stopped(&mut self) -> bool {
        let queued = self.commands.len();
        self.commands.retain(|c| c.name != "stopPropagation");
        self.commands.len() != queued
    }

    /// The pointer moved: the held node's move, or a free pointer's over
    /// the innermost node hearing one.
    pub(super) fn pointer_moved_over(&mut self, x: f32, y: f32, now_ms: f64) -> Option<String> {
        let (view, buttons) = match self.pointer_held {
            Some(key) => (
                self.host.kernel().node_by_key(key)?.id,
                self.pointer_buttons,
            ),
            None if self.contact.is_none() => {
                let hit = self.hit(x, y)?;
                (self.pointer_node(hit, &[EventKind::Pointermove])?, 0)
            }
            None => return None,
        };
        let record = self.pointer_record(view, x, y, -1, buttons)?;
        self.pointer_dispatch(
            view,
            EventKind::Pointermove,
            Event::Pointermove(record),
            now_ms,
        )
    }

    /// A button other than the primary over no canvas: the first button
    /// down with none held is a `pointerdown`, the last up a `pointerup`,
    /// and a chord changes the held buttons the moves report. True when a
    /// `pointerup` handler prevented its default (a back or forward
    /// button's history step, LLP 1115.000 D5.5).
    pub(crate) fn aux_pointer(
        &mut self,
        before: u32,
        after: u32,
        x: f32,
        y: f32,
        now_ms: f64,
    ) -> bool {
        let primary = self.pointer_buttons & 1;
        let buttons = primary | after as u8;
        let mut prevented = false;
        let error = if self.pointer_held.is_none() && before == 0 && after != 0 {
            // Any button's press outside a popover light-dismisses it (HTML).
            if !self.alerts.is_empty() && !self.alert_inert() {
                self.alert_pointer(x, y, now_ms);
            }
            self.pointer_pressed_with(x, y, after as u8, now_ms)
        } else if self.pointer_held.is_some() && buttons == 0 {
            let error;
            (error, prevented) = self.pointer_lifted_by(
                Some((x, y)),
                Some(dom_button((before & !after) as u8)),
                now_ms,
            );
            error
        } else {
            if self.pointer_held.is_some() {
                self.pointer_buttons = buttons;
            }
            None
        };
        if let Some(e) = error {
            eprintln!("exact: {e}");
        }
        prevented
    }

    /// The held pointer lifted: `pointerup`
    /// for every node that held it still in the tree, innermost first.
    pub(super) fn pointer_lifted(&mut self, at: Option<(f32, f32)>, now_ms: f64) -> Option<String> {
        self.pointer_lifted_by(at, Some(0), now_ms).0
    }

    /// A released button or a cancelled contact (no button changed).
    pub(super) fn pointer_lifted_by(
        &mut self,
        at: Option<(f32, f32)>,
        button: Option<i8>,
        now_ms: f64,
    ) -> (Option<String>, bool) {
        if self.pointer_held.take().is_none() {
            return (None, false);
        }
        let (kind, id) = (self.pointers.primary_kind, self.pointers.primary_id);
        self.pointer_buttons = 0;
        let path = std::mem::take(&mut self.pointer_path);
        let Some(at) = at.or(self.contact_position()).or(self.pointer) else {
            return (None, false);
        };
        let mut error = None;
        // The caller retires the contact after the up's walk.
        let outer = std::mem::replace(&mut self.pointer_walking, true);
        self.stopped();
        let from = self.commands.len();
        for key in path {
            let Some(view) = self.host.kernel().node_by_key(key).map(|n| n.id) else {
                continue;
            };
            let Some(record) = record_for(self, view, at, button.unwrap_or(-1), 0, kind, id) else {
                continue;
            };
            let (kind, event) = if button.is_some() {
                (EventKind::Pointerup, Event::Pointerup(record))
            } else {
                (EventKind::Pointercancel, Event::Pointercancel(record))
            };
            let failed = self.pointer_dispatch(view, kind, event, now_ms);
            error = error.or(failed);
            if self.stopped() {
                break;
            }
        }
        self.pointer_walking = outer;
        (error, self.prevented_since(from))
    }

    /// Whether a wheel at a viewport point is heard tick by tick: a canvas
    /// there takes input, or a node from the hit up hears `wheel`. A host
    /// that sums a wheel's ticks between frames (#3125) sends these ticks
    /// one at a time, so each is its own `wheel` event, as the web's.
    pub fn wheel_heard_at(&mut self, x: f32, y: f32) -> bool {
        let Some(hit) = self.hit(x, y) else {
            return false;
        };
        self.surfaces.wants_input(hit) || self.pointer_node(hit, &[EventKind::Wheel]).is_some()
    }

    /// DOM's `wheel` at a viewport point (studio diary R3): every enabled
    /// node from the hit up that hears it, innermost first, as it bubbles,
    /// each with its `WheelEvent` (pixels, the web's sign), until one calls
    /// `stopPropagation()`. True when one called `preventDefault()`: the
    /// caller does not scroll.
    pub(crate) fn wheel_event(&mut self, x: f32, y: f32, dx: f32, dy: f32) -> bool {
        let mut path = Vec::new();
        let mut at = self.hit(x, y);
        while let Some(hit) = at.and_then(|hit| self.pointer_node(hit, &[EventKind::Wheel])) {
            path.push(hit);
            at = self.listener_parent(self.host.kernel(), hit);
        }
        let mut prevented = false;
        let outer = std::mem::replace(&mut self.pointer_walking, true);
        self.stopped();
        for view in path {
            let Some(point) = self.pointer_record(view, x, y, -1, 0) else {
                continue;
            };
            let wheel = exact_runner::WheelEvent {
                offset_x: point.offset_x,
                offset_y: point.offset_y,
                delta_x: f64::from(dx),
                delta_y: f64::from(dy),
                delta_mode: 0.0,
                held: point.held,
            };
            let now = self.pointer_now();
            let from = self.commands.len();
            if let Some(error) =
                self.pointer_dispatch(view, EventKind::Wheel, Event::Wheel(wheel), now)
            {
                self.host.log(error);
            }
            prevented |= self.prevented_since(from);
            if self.stopped() {
                break;
            }
        }
        self.walked(outer);
        prevented
    }
}

#[cfg(test)]
#[path = "touch_tests.rs"]
mod touch_tests;

/// DOM's `MouseEvent.button` for the lowest of `buttons`' bits (UI Events):
/// primary 1 is 0, auxiliary 4 is 1, secondary 2 is 2, back 8 is 3 and
/// forward 16 is 4.
pub(crate) fn dom_button(buttons: u8) -> i8 {
    match buttons.isolate_lowest_one() {
        2 => 2,
        4 => 1,
        8 => 3,
        16 => 4,
        _ => 0,
    }
}
