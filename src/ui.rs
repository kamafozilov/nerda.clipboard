//! The shelf's state and behaviour: what is listed, what is selected, how keys act on it,
//! and when the panel shows and hides.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use rune::{AppHandle, DisplayTarget, Image, ImageCache, Key, KeyEvent, Mods, OverlayPlacement, PopupAnchor, PopupItem, PopupMenu, Shortcut, SystemMaterial, TextEdit, Tx, Waker};

use crate::config::Config;
use crate::model::{Entry, Filter, unix_now};
use crate::pasteboard;
use crate::status_item;
use crate::store::{Event, Op, Store};

/// The panel's height, and the window's: the panel plus room for its shadow and the margin
/// under it.
pub const PANEL_H: f32 = 312.0;
pub const MARGIN: f32 = 10.0;
pub const SHADOW_ROOM: f32 = 44.0;
pub const WINDOW_H: f32 = PANEL_H + SHADOW_ROOM + MARGIN;

/// How long the panel takes to leave before its window hides.
const CLOSE_SECONDS: f64 = 0.14;
/// Half of the caret's blink cycle, as AppKit's insertion point.
const BLINK_SECONDS: f64 = 0.53;
/// A card, and the strip of them: only the cards near the viewport are built, so the shelf
/// costs the same however long the history is.
pub const CARD_W: f32 = 236.0;
pub const CARD_GAP: f32 = 12.0;
pub const CARD_PITCH: f32 = CARD_W + CARD_GAP;
/// Space before the first card and after the last.
pub const STRIP_PAD: f32 = 16.0;
/// Cards built beyond each edge of the viewport, so a scroll never shows a gap.
pub const OVERSCAN: usize = 4;
/// The viewport's width before its first layout reports one.
pub const FALLBACK_VIEWPORT: f32 = 1512.0;
/// How many cards one step of the built range spans.
pub const STEP: usize = 2;

/// The width of a strip of `count` cards.
pub fn strip_width(count: usize) -> f32 {
    2.0 * STRIP_PAD + count as f32 * CARD_PITCH - if count > 0 { CARD_GAP } else { 0.0 }
}

/// The positions of the cards to build for a viewport `viewport` wide scrolled to `offset`.
pub fn mounted(offset: f32, viewport: f32, count: usize) -> Range<usize> {
    let first = ((offset - STRIP_PAD).max(0.0) / CARD_PITCH) as usize;
    let visible = (viewport / CARD_PITCH).ceil() as usize + 1;
    let from = first.saturating_sub(OVERSCAN).min(count);
    from..(first + visible + OVERSCAN).min(count)
}

/// A destructive step the footer asks about before it happens: ↩ confirms, esc cancels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Confirm {
    /// Delete the chosen entries (more than one).
    Delete,
    /// Delete every unpinned entry.
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    Hidden,
    Shown,
    /// Leaving; the window hides at `due` on the app clock.
    Closing { due: f64 },
}

pub struct Ui {
    pub me: AppHandle<Ui>,
    pub store: Option<Store>,
    pub material: SystemMaterial,
    pub shortcut: String,
    /// A headless render: no native window, pasteboard or history file.
    pub demo: bool,
    pub entries: Vec<Entry>,
    pub query: TextEdit,
    pub filter: Filter,
    /// Index into [`Ui::listed`]: the card the keys act on.
    pub selected: usize,
    /// Entries chosen together with ⌘A, ⌘-click or ⇧-click. Empty means the selected card
    /// alone is chosen. Only ever holds listed entries: changing the filter or the search
    /// clears it.
    pub marked: HashSet<i64>,
    /// A bulk delete waiting for ↩ in the footer.
    pub confirm: Option<Confirm>,
    pub phase: Phase,
    /// Unix seconds when the shelf last opened: what card ages count from.
    pub now: i64,
    pub images: Option<Rc<ImageCache>>,
    pub thumbs: HashMap<i64, Image>,
    pub icons: HashMap<String, Image>,
    /// The strip's scroll offset and viewport width, as its last frame drew it.
    pub scroll: Rc<Cell<[f32; 2]>>,
    /// Which [`STEP`]-card stretch of the strip the viewport starts in: what the built range
    /// follows, so a scroll re-runs the view once per step, not once per frame.
    pub step: usize,
    pub notice: Option<String>,
    pub paused: bool,
    /// Whether the icon shows in the menu bar; the ⋯ menu offers the other.
    pub menu_bar_icon: bool,
    /// The search caret's blink: whether it shows, and when it next flips.
    pub caret_on: bool,
    pub blink_due: f64,
}

impl Ui {
    pub fn new(me: AppHandle<Ui>, store: Option<Store>, config: &Config, demo: bool) -> Ui {
        let mut query = TextEdit::new("");
        query.focused = true;
        Ui {
            me,
            store,
            material: if config.material.eq_ignore_ascii_case("popover") { SystemMaterial::Popover } else { SystemMaterial::Glass },
            shortcut: rune::Chord::parse(&config.shortcut).map_or_else(|_| config.shortcut.clone(), |chord| chord.label()),
            demo,
            entries: if demo { crate::demo::entries() } else { Vec::new() },
            query,
            filter: Filter::All,
            selected: 0,
            marked: HashSet::new(),
            confirm: None,
            phase: if demo { Phase::Shown } else { Phase::Hidden },
            now: unix_now(),
            images: None,
            thumbs: HashMap::new(),
            icons: HashMap::new(),
            scroll: Rc::new(Cell::new([0.0, 0.0])),
            step: 0,
            notice: None,
            paused: false,
            menu_bar_icon: config.show_menu_bar_icon,
            caret_on: true,
            blink_due: 0.0,
        }
    }

    /// Indices into `entries` of what the filter and the search leave, in order.
    pub fn listed(&self) -> Vec<usize> {
        let query = self.query.text.trim().to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.filter.accepts(e) && (query.is_empty() || e.search.contains(&query) || e.app_name.to_lowercase().contains(&query)))
            .map(|(i, _)| i)
            .collect()
    }

    /// Shows the caret solid and restarts its blink: after opening and after every key.
    fn hold_caret(&mut self, tx: &mut Tx) {
        self.caret_on = true;
        self.blink_due = tx.clock() + BLINK_SECONDS;
        tx.wake_at(self.blink_due);
    }

    fn selected_entry(&self) -> Option<&Entry> {
        self.listed().get(self.selected).map(|&i| &self.entries[i])
    }

    /// The ids the bulk actions act on, in listed order: the marked entries, or the selected
    /// one when nothing is marked.
    pub fn chosen(&self) -> Vec<i64> {
        if self.marked.is_empty() {
            return self.selected_entry().map(|e| e.id).into_iter().collect();
        }
        self.listed().into_iter().map(|i| self.entries[i].id).filter(|id| self.marked.contains(id)).collect()
    }

    /// Whether the card for `id` shows as chosen.
    pub fn is_chosen(&self, id: i64, position: usize) -> bool {
        if self.marked.is_empty() { position == self.selected } else { self.marked.contains(&id) }
    }

    /// Drops the marks and any question the footer is asking.
    pub fn unmark(&mut self) {
        self.marked.clear();
        self.confirm = None;
    }

    fn send(&self, op: Op) {
        if let Some(store) = &self.store {
            store.send(op);
        }
    }

    /// Loads the thumbnails and app icons the visible cards need and drops the rest.
    pub fn sync_images(&mut self) {
        let Some(cache) = self.images.clone() else { return };
        let listed = self.listed();
        // Hidden, the shelf keeps what its first cards need, so it opens complete.
        let range = if self.phase == Phase::Hidden { mounted(0.0, FALLBACK_VIEWPORT, listed.len()) } else { self.mounted_now(listed.len()) };
        let wanted: HashSet<i64> = listed[range].iter().map(|&i| self.entries[i].id).collect();
        self.thumbs.retain(|id, _| wanted.contains(id));
        for entry in &self.entries {
            if wanted.contains(&entry.id)
                && !self.thumbs.contains_key(&entry.id)
                && let Some(path) = &entry.thumb
            {
                let image = cache.file(path, 240.0, 2.0);
                if self.demo {
                    // A headless render draws one frame: have the picture ready for it.
                    let _ = image.wait();
                }
                self.thumbs.insert(entry.id, image);
            }
            if !entry.app_path.is_empty() && !self.icons.contains_key(&entry.app_path) {
                self.icons.insert(entry.app_path.clone(), cache.app_icon(&entry.app_path, 16.0));
            }
        }
        let used: HashSet<&str> = self.entries.iter().map(|e| e.app_path.as_str()).collect();
        self.icons.retain(|path, _| used.contains(path.as_str()));
    }

    fn viewport(&self) -> [f32; 2] {
        let [offset, width] = self.scroll.get();
        [offset, if width > 0.0 { width } else { FALLBACK_VIEWPORT }]
    }

    /// The cards built right now: the viewport from the start of its step, a step wider.
    pub fn mounted_now(&self, count: usize) -> Range<usize> {
        let span = STEP as f32 * CARD_PITCH;
        mounted(self.step as f32 * span + STRIP_PAD, self.viewport()[1] + span, count)
    }

    /// Collapses a selection in the search text to its caret, once the keys act on the cards
    /// again: ⌘C and ⌘⌫ then reach the chosen cards, not the text.
    fn leave_search_text(&mut self) {
        if self.query.anchor != self.query.focus {
            self.query.set_caret(self.query.focus);
        }
    }

    fn select(&mut self, position: usize, tx: &mut Tx) {
        self.leave_search_text();
        let count = self.listed().len();
        if count == 0 {
            self.selected = 0;
            return;
        }
        self.selected = position.min(count - 1);
        // Scroll by position, not by key: the card may not be built yet.
        let [offset, width] = self.viewport();
        let left = STRIP_PAD + self.selected as f32 * CARD_PITCH;
        if left - STRIP_PAD < offset {
            tx.scroll_to("strip", left - STRIP_PAD, 0.0);
        } else if left + CARD_W + STRIP_PAD > offset + width {
            tx.scroll_to("strip", left + CARD_W + STRIP_PAD - width, 0.0);
        }
        self.sync_images();
    }

    /// Back to the first card of whatever is listed, after the filter or the search changed.
    pub fn rewind(&mut self, tx: &mut Tx) {
        self.unmark();
        self.selected = 0;
        tx.scroll_to_x("strip", 0.0);
        self.sync_images();
    }
}

/// The strip's content moved to `x` in the window: a scroll. Only crossing into another
/// step changes what is built; any other frame of the scroll leaves the view alone.
pub fn strip_moved(s: &mut Ui, x: f32, tx: &mut Tx) {
    let step = ((MARGIN - x).max(0.0) / (CARD_PITCH * STEP as f32)) as usize;
    if step == s.step {
        tx.live_only();
    } else {
        s.step = step;
        s.sync_images();
    }
}

pub fn card_key(id: i64) -> String {
    format!("card-{id}")
}

pub fn setup(s: &mut Ui, waker: Waker) {
    s.images = Some(Rc::new(ImageCache::new(waker)));
    s.sync_images();
}

/// The global shortcut: opens the shelf on the display under the pointer, or closes it.
pub fn toggle(s: &mut Ui, tx: &mut Tx) {
    if s.phase == Phase::Shown { close(s, tx) } else { open(s, tx) }
}

pub fn open(s: &mut Ui, tx: &mut Tx) {
    s.now = unix_now();
    s.filter = Filter::All;
    s.query.clear();
    s.query.focused = true;
    s.selected = 0;
    s.unmark();
    s.scroll.set([0.0, s.scroll.get()[1]]);
    s.step = 0;
    if s.notice.is_some() && pasteboard::can_paste(false) {
        s.notice = None;
    }
    // The window spans the display's width and sits on its bottom edge, above the Dock.
    if let Some(screen) = pasteboard::pointer_screen() {
        let placement = OverlayPlacement::Rect {
            x: 0.0,
            y: screen.height - screen.bottom_inset - WINDOW_H,
            width: screen.width,
            height: WINDOW_H,
        };
        s.me.place(DisplayTarget::UnderPointer, placement);
    }
    s.me.open();
    time_reveal(&s.me);
    s.phase = Phase::Shown;
    s.hold_caret(tx);
    tx.scroll_to_x("strip", 0.0);
    s.sync_images();
}

/// With `NERDA_CLIPBOARD_DEBUG` set, reports how long the shelf took to reach the screen
/// after the shortcut asked for it.
fn time_reveal(me: &AppHandle<Ui>) {
    if !crate::debugging() || me.is_visible() {
        return;
    }
    let (me, asked) = (me.clone(), std::time::Instant::now());
    std::thread::spawn(move || {
        while !me.is_visible() && asked.elapsed().as_secs() < 2 {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        crate::debug(|| format!("shelf on screen {:.1} ms after the shortcut", asked.elapsed().as_secs_f64() * 1e3));
    });
}

pub fn close(s: &mut Ui, tx: &mut Tx) {
    if s.phase != Phase::Shown {
        return;
    }
    let due = tx.clock() + CLOSE_SECONDS;
    s.phase = Phase::Closing { due };
    tx.wake_at(due);
}

pub fn poll(s: &mut Ui, clock: f64, tx: &mut Tx) -> bool {
    match s.phase {
        Phase::Closing { due } if clock >= due => {
            s.phase = Phase::Hidden;
            s.me.hide();
            s.selected = 0;
            s.unmark();
            s.caret_on = true;
            s.sync_images();
            false
        }
        // The caret blinks only while the shelf shows, so a hidden shelf never wakes.
        Phase::Shown if !s.demo && clock >= s.blink_due => {
            blink(s, tx);
            s.blink_due = clock + BLINK_SECONDS;
            tx.wake_at(s.blink_due);
            true
        }
        _ => false,
    }
}

/// Flips the caret. Rune lands a caret colour change in one frame today; `instant` keeps a
/// blink at one frame should that colour ever get a spring.
pub(crate) fn blink(s: &mut Ui, tx: &mut Tx) {
    tx.instant();
    s.caret_on = !s.caret_on;
}

/// A click outside the panel, or another app coming forward, puts the shelf away.
pub fn on_focus(s: &mut Ui, focused: bool, tx: &mut Tx) {
    if !focused && !s.demo {
        close(s, tx);
    }
}

/// An event from the history thread.
pub fn apply(s: &mut Ui, event: Event, tx: &mut Tx) {
    // The shelf is usually hidden when history changes; when it shows, nothing should slide.
    tx.instant();
    let selected_id = s.selected_entry().map(|e| e.id);
    match event {
        Event::Loaded(entries) => s.entries = entries,
        Event::Captured(entry) => {
            s.entries.retain(|e| e.id != entry.id);
            s.thumbs.remove(&entry.id);
            s.entries.insert(0, entry);
        }
        Event::Trimmed(ids) => s.entries.retain(|e| !ids.contains(&e.id)),
        Event::NeedsAccessibility => {
            s.notice = Some("Copied. Allow Nerda Clipboard in System Settings → Privacy & Security → Accessibility to paste directly.".to_owned());
        }
    }
    // Marks follow their entries; one that is gone, or no longer listed, goes too.
    let listed = s.listed();
    let still: HashSet<i64> = listed.iter().map(|&i| s.entries[i].id).collect();
    s.marked.retain(|id| still.contains(id));
    if s.marked.is_empty() && s.confirm == Some(Confirm::Delete) {
        s.confirm = None;
    }
    // Keep the selection on the same entry while the shelf is open.
    s.selected = match selected_id.filter(|_| s.phase == Phase::Shown) {
        Some(id) => listed.iter().position(|&i| s.entries[i].id == id).unwrap_or(0),
        None => 0,
    };
    s.sync_images();
}

/// Pastes (or with `keystroke` off, only copies) the entry at `position` and closes.
fn activate(s: &mut Ui, position: usize, plain: bool, keystroke: bool, tx: &mut Tx) {
    let Some(&i) = s.listed().get(position) else { return };
    let id = s.entries[i].id;
    s.send(Op::Paste { id, plain, keystroke });
    close(s, tx);
}

pub fn paste_card(s: &mut Ui, id: i64, tx: &mut Tx) {
    if let Some(position) = s.listed().iter().position(|&i| s.entries[i].id == id) {
        activate(s, position, false, true, tx);
    }
}

/// A click on a card: selects it alone, or with ⌘ adds it to the marked cards or takes it
/// out, or with ⇧ marks every card from the selected one to it.
pub fn click_card(s: &mut Ui, id: i64, mods: Mods, tx: &mut Tx) {
    let listed = s.listed();
    let Some(position) = listed.iter().position(|&i| s.entries[i].id == id) else { return };
    s.confirm = None;
    if mods.cmd {
        if s.marked.is_empty()
            && let Some(&i) = listed.get(s.selected)
        {
            s.marked.insert(s.entries[i].id);
        }
        if !s.marked.remove(&id) {
            s.marked.insert(id);
        }
        // One card left marked is the same as selecting it alone.
        if s.marked.len() <= 1 {
            let only = s.marked.drain().next().unwrap_or(id);
            let position = listed.iter().position(|&i| s.entries[i].id == only).unwrap_or(position);
            s.select(position, tx);
            return;
        }
    } else if mods.shift && position != s.selected {
        let (from, to) = (s.selected.min(position), s.selected.max(position));
        s.marked = listed[from..=to].iter().map(|&i| s.entries[i].id).collect();
    } else {
        s.marked.clear();
    }
    s.select(position, tx);
}

pub fn select_card(s: &mut Ui, id: i64, tx: &mut Tx) {
    click_card(s, id, tx.mods(), tx);
}

/// Marks every listed card: ⌘A, or Select All in a menu.
pub fn select_all(s: &mut Ui) {
    let listed = s.listed();
    s.confirm = None;
    s.marked = if listed.len() > 1 { listed.iter().map(|&i| s.entries[i].id).collect() } else { HashSet::new() };
    if !s.marked.is_empty() {
        s.leave_search_text();
    }
}

/// Whether a key belongs to the search field rather than the cards: an editing key goes to the
/// field while there is text for it to act on, so the search selects, copies and deletes as any
/// text field does, and the shelf keeps its shortcuts for the rest.
pub fn for_search(query: &TextEdit, ev: &KeyEvent) -> bool {
    let (from, to) = query.range();
    let selection = from != to;
    match &ev.key {
        Key::Command('a') => to - from < query.text.len(),
        Key::Command('c') => selection,
        Key::Backspace if ev.mods.cmd => selection,
        Key::Delete => selection || to < query.text.len(),
        Key::Left | Key::Right | Key::Home | Key::End => ev.mods.shift || ev.mods.alt,
        _ => false,
    }
}

/// ⌘⌫: one chosen entry goes at once; several wait for ↩ in the footer. A held key's repeats
/// delete nothing, so one that has just emptied the search never runs on into the cards.
pub fn request_delete(s: &mut Ui, tx: &mut Tx) {
    if tx.key_repeat() {
        return;
    }
    match s.chosen().len() {
        0 => {}
        1 => confirm(s, tx),
        _ => s.confirm = Some(Confirm::Delete),
    }
}

/// Clear Unpinned History, from the shelf's menu: it asks first, as a bulk delete does.
pub fn request_clear(s: &mut Ui) {
    if s.entries.iter().any(|e| !e.pinned) {
        s.marked.clear();
        s.confirm = Some(Confirm::Clear);
    }
}

/// Does what the footer asked about, or deletes the one chosen entry when it asked nothing.
pub fn confirm(s: &mut Ui, tx: &mut Tx) {
    match s.confirm.take() {
        Some(Confirm::Clear) => {
            s.send(Op::Clear);
            s.entries.retain(|e| e.pinned);
            s.thumbs.retain(|id, _| s.entries.iter().any(|e| e.id == *id));
            s.marked.clear();
            s.rewind(tx);
        }
        Some(Confirm::Delete) | None => {
            let ids = s.chosen();
            if ids.is_empty() {
                return;
            }
            // The first chosen card's place is where the selection lands afterwards.
            let listed = s.listed();
            let first = listed.iter().position(|&i| ids.contains(&s.entries[i].id)).unwrap_or(s.selected);
            s.entries.retain(|e| !ids.contains(&e.id));
            for id in &ids {
                s.thumbs.remove(id);
            }
            s.send(Op::Delete(ids));
            s.marked.clear();
            s.select(first, tx);
        }
    }
}

pub fn cancel(s: &mut Ui) {
    s.confirm = None;
}

/// ⌘P: pins the chosen entries, or unpins them when all of them are pinned already.
fn pin_chosen(s: &mut Ui) {
    let ids = s.chosen();
    let pin = s.entries.iter().any(|e| ids.contains(&e.id) && !e.pinned);
    for entry in s.entries.iter_mut().filter(|e| ids.contains(&e.id) && e.pinned != pin) {
        entry.pinned = pin;
        if let Some(store) = &s.store {
            store.send(Op::Pin(entry.id, pin));
        }
    }
    // Unpinning inside the Pinned filter removes cards from the list.
    let still: HashSet<i64> = s.listed().iter().map(|&i| s.entries[i].id).collect();
    s.marked.retain(|id| still.contains(id));
    s.selected = s.selected.min(still.len().saturating_sub(1));
}

fn shortcut(text: &str) -> Option<Shortcut> {
    text.parse().ok()
}

fn item(id: &str, title: impl Into<String>, symbol: &str, keys: &str) -> PopupItem {
    let item = PopupItem::new(id, title).symbol(symbol);
    match shortcut(keys) {
        Some(keys) => item.key_equivalent(keys),
        None => item,
    }
}

/// The ⋯ button's menu: the actions that act on many entries at once, and the menu bar icon,
/// which is how a hidden icon comes back.
pub fn more_menu(s: &Ui) -> PopupMenu {
    let listed = s.listed().len();
    let chosen = s.chosen().len();
    let delete = if chosen > 1 { format!("Delete {chosen} Items…") } else { "Delete".to_owned() };
    PopupMenu::new()
        .item(item("select-all", "Select All", "checkmark.circle", "cmd+a").enabled(listed > 1))
        .item(item("delete", delete, "trash", "cmd+backspace").enabled(chosen > 0))
        .separator()
        .item(item("clear", "Clear Unpinned History…", "xmark.bin", "").enabled(s.entries.iter().any(|e| !e.pinned)))
        .separator()
        .item(item("menu-bar-icon", if s.menu_bar_icon { "Hide Menu Bar Icon" } else { "Show Menu Bar Icon" }, "menubar.rectangle", ""))
}

/// A card's own menu, on a right-click: what the keys do to it, or to all the marked cards
/// when it is one of them.
pub fn card_menu(s: &Ui) -> PopupMenu {
    let ids = s.chosen();
    let one = ids.len() == 1;
    let all_pinned = s.entries.iter().filter(|e| ids.contains(&e.id)).all(|e| e.pinned);
    let count = if one { String::new() } else { format!(" {} Items", ids.len()) };
    let pin = format!("{}{count}", if all_pinned { "Unpin" } else { "Pin" });
    let delete = if one { "Delete".to_owned() } else { format!("Delete{count}…") };
    PopupMenu::new()
        .item(item("paste", "Paste", "doc.on.clipboard", "enter").enabled(one))
        .item(item("paste-plain", "Paste as Plain Text", "textformat", "shift+enter").enabled(one))
        .item(item("copy", "Copy", "doc.on.doc", "cmd+c").enabled(one))
        .separator()
        .item(item("pin", pin, if all_pinned { "pin.slash" } else { "pin" }, "cmd+p"))
        .item(item("delete", delete, "trash", "cmd+backspace"))
}

/// Opens the ⋯ menu under its button.
pub fn open_more_menu(s: &mut Ui, tx: &mut Tx) {
    s.confirm = None;
    tx.popup_menu(more_menu(s), "more", on_menu_pick);
}

/// A right-click on a card: it joins the chosen cards (or replaces them when it wasn't one),
/// then its menu opens at the pointer.
pub fn open_card_menu(s: &mut Ui, id: i64, at: impl Into<PopupAnchor>, tx: &mut Tx) {
    let listed = s.listed();
    let Some(position) = listed.iter().position(|&i| s.entries[i].id == id) else { return };
    s.confirm = None;
    if !s.marked.contains(&id) {
        s.marked.clear();
    }
    s.select(position, tx);
    tx.popup_menu(card_menu(s), at.into(), on_menu_pick);
}

/// What either menu's pick does. A pick that lands after the shelf went away is dropped.
pub fn on_menu_pick(s: &mut Ui, picked: Option<&str>, tx: &mut Tx) {
    if s.phase != Phase::Shown {
        return;
    }
    match picked {
        Some("select-all") => select_all(s),
        Some("delete") => request_delete(s, tx),
        Some("clear") => request_clear(s),
        Some("paste") => activate(s, s.selected, false, true, tx),
        Some("paste-plain") => activate(s, s.selected, true, true, tx),
        Some("copy") => activate(s, s.selected, false, false, tx),
        Some("pin") => pin_chosen(s),
        Some("menu-bar-icon") => set_menu_bar_icon(s, !s.menu_bar_icon),
        _ => {}
    }
}

pub fn set_filter(s: &mut Ui, filter: Filter, tx: &mut Tx) {
    if s.filter != filter {
        s.filter = filter;
        s.rewind(tx);
    }
}

pub fn set_paused(s: &mut Ui, paused: bool) {
    s.paused = paused;
    s.send(Op::Pause(paused));
}

/// Shows or hides the menu bar icon, from its own menu or the shelf's ⋯ menu.
pub fn set_menu_bar_icon(s: &mut Ui, shown: bool) {
    s.menu_bar_icon = shown;
    status_item::set_visible(shown);
}

pub fn clear_history(s: &mut Ui) {
    s.send(Op::Clear);
}

/// Keys, seen before the search field: arrows move between cards, the rest act on the
/// selected one. Anything not taken types into the search.
pub fn on_key(s: &mut Ui, ev: &KeyEvent, tx: &mut Tx) -> bool {
    s.hold_caret(tx);
    // While the footer asks, ↩ answers yes and esc no; any other key drops the question, but
    // not the repeats of the key that asked it.
    if s.confirm.is_some() {
        match ev.key {
            Key::Enter => {
                confirm(s, tx);
                return true;
            }
            Key::Escape => {
                cancel(s);
                return true;
            }
            _ if tx.key_repeat() => return true,
            _ => s.confirm = None,
        }
    }
    if for_search(&s.query, ev) {
        return false;
    }
    let count = s.listed().len();
    let last = count.saturating_sub(1);
    // Moving the selection leaves the marks behind.
    let go = |s: &mut Ui, position: usize, tx: &mut Tx| {
        s.marked.clear();
        s.select(position, tx);
    };
    match &ev.key {
        Key::Left if ev.mods.cmd => go(s, 0, tx),
        Key::Right if ev.mods.cmd => go(s, last, tx),
        Key::Left => go(s, s.selected.saturating_sub(1), tx),
        Key::Right => go(s, s.selected + 1, tx),
        Key::Home => go(s, 0, tx),
        Key::End => go(s, last, tx),
        Key::Enter => activate(s, s.selected, ev.mods.shift || ev.mods.alt, true, tx),
        Key::Escape if !s.marked.is_empty() => s.marked.clear(),
        Key::Escape if !s.query.text.is_empty() => {
            s.query.clear();
            s.rewind(tx);
        }
        Key::Escape => close(s, tx),
        Key::Tab => {
            let filter = s.filter.step(if ev.mods.shift { -1 } else { 1 });
            set_filter(s, filter, tx);
        }
        Key::Backspace if ev.mods.cmd => request_delete(s, tx),
        Key::Delete => request_delete(s, tx),
        // With the search empty or already selected, ⌘A selects the cards.
        Key::Command('a') => select_all(s),
        Key::Command('c') => activate(s, s.selected, false, false, tx),
        Key::Command('p') => pin_chosen(s),
        Key::Command('q') => tx.quit(),
        Key::Command(c @ '1'..='9') => {
            let position = (*c as u8 - b'1') as usize;
            if position < count {
                activate(s, position, ev.mods.shift || ev.mods.alt, true, tx);
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Kind;
    use rune::{Env, Mods, Runtime};
    use std::sync::mpsc::Receiver;

    fn entry(id: i64, kind: Kind, preview: &str, app: &str) -> Entry {
        Entry {
            id,
            kind,
            preview: preview.to_owned(),
            search: preview.to_lowercase(),
            detail: String::new(),
            app_name: app.to_owned(),
            app_path: String::new(),
            used: 1_000_000 - id,
            pinned: false,
            thumb: None,
            color: None,
        }
    }

    /// The history every shelf test starts from, newest first. Its own data, not the sample the
    /// screenshots use: two links and two texts mention "rune", and the fifth entry is pinned.
    fn history() -> Vec<Entry> {
        let mut list = vec![
            entry(1, Kind::Text, "Notes from the rune planning call", "Notes"),
            entry(2, Kind::Link, "https://example.com/rune", "Safari"),
            entry(3, Kind::Image, "Image", "Screenshot"),
            entry(4, Kind::Color, "#0a84ff", "Figma"),
            entry(5, Kind::Text, "Buy lemons and basil", "Notes"),
            entry(6, Kind::Files, "report.pdf\nbudget.xlsx", "Finder"),
            entry(7, Kind::Link, "https://example.org/rune/docs", "Safari"),
            entry(8, Kind::Text, "cargo test --release", "Terminal"),
            entry(9, Kind::Text, "rune release checklist", "Notes"),
        ];
        list[4].pinned = true;
        list
    }

    /// The shelf open on [`history`], as the app runs it (not a headless sample render), and
    /// what it sends to the history.
    fn recording() -> (Runtime<Ui>, Receiver<Op>) {
        let app = rune::App::new(rune::AppSpec::new("test", (1280.0, WINDOW_H), || unreachable!(), crate::view::view));
        let (store, ops) = Store::recording();
        let mut ui = Ui::new(app.handle(), Some(store), &Config::default(), false);
        ui.entries = history();
        let mut rt = Runtime::new(ui, crate::view::view, (1280.0, WINDOW_H), Env { system_dark: true, scale: 2.0 });
        rt.update(open);
        rt.frame(0.0);
        (rt, ops)
    }

    fn runtime() -> Runtime<Ui> {
        recording().0
    }

    fn sent(ops: &Receiver<Op>) -> Vec<Op> {
        ops.try_iter().collect()
    }

    fn search(rt: &mut Runtime<Ui>, text: &str) {
        for c in text.chars() {
            key(rt, Key::Text(c.to_string()), Mods::default());
        }
    }

    fn key(rt: &mut Runtime<Ui>, key: Key, mods: Mods) {
        rt.key(KeyEvent { key, mods });
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn arrows_move_the_selection_and_stop_at_the_ends() {
        let mut rt = runtime();
        key(&mut rt, Key::Left, Mods::default());
        assert_eq!(rt.state.selected, 0);
        key(&mut rt, Key::Right, Mods::default());
        key(&mut rt, Key::Right, Mods::default());
        assert_eq!(rt.state.selected, 2);
        key(&mut rt, Key::End, Mods::default());
        assert_eq!(rt.state.selected, rt.state.entries.len() - 1);
        key(&mut rt, Key::Right, Mods::default());
        assert_eq!(rt.state.selected, rt.state.entries.len() - 1);
    }

    #[test]
    fn typing_searches_and_escape_clears_before_it_closes() {
        let mut rt = runtime();
        search(&mut rt, "rune");
        assert_eq!(rt.state.query.text, "rune");
        let listed = rt.state.listed();
        assert!(!listed.is_empty() && listed.len() < rt.state.entries.len());
        assert!(listed.iter().all(|&i| rt.state.entries[i].search.contains("rune")));
        key(&mut rt, Key::Escape, Mods::default());
        assert_eq!(rt.state.query.text, "");
        assert_eq!(rt.state.phase, Phase::Shown);
        key(&mut rt, Key::Escape, Mods::default());
        assert!(matches!(rt.state.phase, Phase::Closing { .. }));
    }

    #[test]
    fn tab_cycles_filters_both_ways_and_each_lists_only_its_kind() {
        let mut rt = runtime();
        key(&mut rt, Key::Tab, SHIFT);
        assert_eq!(rt.state.filter, Filter::Pinned, "⇧⇥ from the first filter wraps to the last");
        key(&mut rt, Key::Tab, Mods::default());
        assert_eq!(rt.state.filter, Filter::All, "⇥ from the last wraps to the first");
        key(&mut rt, Key::Tab, Mods::default());
        key(&mut rt, Key::Tab, Mods::default());
        assert_eq!(rt.state.filter, Filter::Links);
        assert_eq!(listed_ids(&rt), vec![2, 7]);
        key(&mut rt, Key::Tab, SHIFT);
        assert_eq!(rt.state.filter, Filter::Text);
    }

    #[test]
    fn pinning_and_deleting_act_on_the_selected_card() {
        let (mut rt, ops) = recording();
        key(&mut rt, Key::Right, Mods::default());
        key(&mut rt, Key::Command('p'), CMD);
        assert!(rt.state.entries.iter().find(|e| e.id == 2).unwrap().pinned);
        key(&mut rt, Key::Delete, Mods::default());
        assert!(rt.state.entries.iter().all(|e| e.id != 2));
        assert_eq!(sent(&ops), vec![Op::Pin(2, true), Op::Delete(vec![2])]);
    }

    #[test]
    fn enter_pastes_the_selected_card_of_what_the_search_and_filter_list() {
        let (mut rt, ops) = recording();
        search(&mut rt, "rune");
        rt.update(|s, tx| set_filter(s, Filter::Links, tx));
        rt.frame(1.0 / 60.0);
        key(&mut rt, Key::Right, Mods::default());
        key(&mut rt, Key::Enter, Mods::default());
        assert_eq!(sent(&ops), vec![Op::Paste { id: 7, plain: false, keystroke: true }], "the second listed link, not the second entry");
        assert!(matches!(rt.state.phase, Phase::Closing { .. }));
    }

    #[test]
    fn each_way_of_pasting_sends_the_entry_and_the_form_it_asked_for() {
        let paste = |id, plain, keystroke| Op::Paste { id, plain, keystroke };
        let open_menu_and_pick = |rt: &mut Runtime<Ui>, id: i64, pick: &'static str| {
            rt.update(move |s, tx| open_card_menu(s, id, (10.0, 10.0), tx));
            rt.frame(1.0 / 60.0);
            rt.resolve_popup(Some(pick)).unwrap();
            rt.frame(1.0 / 60.0);
        };
        // After a search for "rune", the shelf lists entries 1, 2, 7 and 9.
        let cases: [(&str, Box<dyn Fn(&mut Runtime<Ui>)>, Op); 7] = [
            ("⇧↩", Box::new(|rt| key(rt, Key::Enter, SHIFT)), paste(1, true, true)),
            ("⌥↩", Box::new(|rt| key(rt, Key::Enter, Mods { alt: true, ..Mods::default() })), paste(1, true, true)),
            ("⌘C", Box::new(|rt| key(rt, Key::Command('c'), CMD)), paste(1, false, false)),
            ("⌘3", Box::new(|rt| key(rt, Key::Command('3'), CMD)), paste(7, false, true)),
            ("the card's double-click handler", Box::new(|rt| {
                rt.update(|s, tx| paste_card(s, 9, tx));
                rt.frame(1.0 / 60.0);
            }), paste(9, false, true)),
            ("Paste as Plain Text", Box::new(move |rt| open_menu_and_pick(rt, 9, "paste-plain")), paste(9, true, true)),
            ("Copy", Box::new(move |rt| open_menu_and_pick(rt, 2, "copy")), paste(2, false, false)),
        ];
        for (how, act, expected) in cases {
            let (mut rt, ops) = recording();
            search(&mut rt, "rune");
            act(&mut rt);
            assert_eq!(sent(&ops), vec![expected], "{how}");
        }
    }

    #[test]
    fn a_number_past_the_listed_cards_pastes_nothing() {
        let (mut rt, ops) = recording();
        search(&mut rt, "rune");
        key(&mut rt, Key::Command('5'), CMD);
        assert!(sent(&ops).is_empty());
        assert_eq!(rt.state.phase, Phase::Shown);
    }

    #[test]
    fn losing_focus_puts_the_shelf_away() {
        let mut rt = runtime();
        rt.update(|s, tx| on_focus(s, false, tx));
        assert!(matches!(rt.state.phase, Phase::Closing { .. }));
    }

    #[test]
    fn a_new_copy_goes_first_and_a_repeat_does_not_duplicate() {
        let mut rt = runtime();
        let mut entry = rt.state.entries[3].clone();
        let before = rt.state.entries.len();
        entry.used += 100;
        let id = entry.id;
        rt.update(move |s, tx| apply(s, Event::Captured(entry), tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.entries.len(), before);
        assert_eq!(rt.state.entries[0].id, id);
    }

    const CMD: Mods = Mods { cmd: true, shift: false, ctrl: false, alt: false, logo: false };
    const SHIFT: Mods = Mods { cmd: false, shift: true, ctrl: false, alt: false, logo: false };

    fn click(rt: &mut Runtime<Ui>, id: i64, mods: Mods) {
        rt.update(move |s, tx| click_card(s, id, mods, tx));
        rt.frame(1.0 / 60.0);
    }

    fn listed_ids(rt: &Runtime<Ui>) -> Vec<i64> {
        rt.state.listed().iter().map(|&i| rt.state.entries[i].id).collect()
    }

    fn menu_ids(menu: &PopupMenu) -> Vec<&str> {
        menu.entries().iter().filter_map(|e| match e { rune::PopupEntry::Item(i) => Some(i.id()), _ => None }).collect()
    }

    #[test]
    fn cmd_a_marks_every_listed_card_and_a_bulk_delete_asks_before_it_happens() {
        let mut rt = runtime();
        let all = rt.state.entries.len();
        key(&mut rt, Key::Command('a'), CMD);
        assert_eq!(rt.state.marked.len(), all);
        assert_eq!(rt.state.query.text, "", "⌘A selects cards, not the search text");
        key(&mut rt, Key::Backspace, CMD);
        assert_eq!(rt.state.confirm, Some(Confirm::Delete));
        assert_eq!(rt.state.entries.len(), all, "nothing goes before ↩");
        assert!(rt.find("confirm-delete").is_some(), "the footer shows the question");
        key(&mut rt, Key::Enter, Mods::default());
        assert!(rt.state.entries.is_empty());
        assert_eq!(rt.state.phase, Phase::Shown, "↩ answered the question; it did not paste");
        assert!(rt.state.marked.is_empty() && rt.state.confirm.is_none());
    }

    #[test]
    fn cmd_a_selects_the_search_text_even_when_nothing_matches() {
        let mut rt = runtime();
        search(&mut rt, "dsadasdsa");
        key(&mut rt, Key::Command('a'), CMD);
        search(&mut rt, "x");
        assert_eq!(rt.state.query.text, "x", "typing replaces the selected search");
    }

    #[test]
    fn a_second_cmd_a_marks_every_card_the_search_lists_for_a_bulk_delete() {
        let (mut rt, ops) = recording();
        search(&mut rt, "rune");
        key(&mut rt, Key::Command('a'), CMD);
        assert!(rt.state.marked.is_empty(), "the first ⌘A selects the search text");
        key(&mut rt, Key::Command('a'), CMD);
        assert_eq!(rt.state.chosen(), vec![1, 2, 7, 9]);
        key(&mut rt, Key::Backspace, CMD);
        key(&mut rt, Key::Enter, Mods::default());
        assert_eq!(sent(&ops), vec![Op::Delete(vec![1, 2, 7, 9])]);
        assert_eq!(rt.state.query.text, "rune", "the search is kept");
    }

    #[test]
    fn cmd_c_copies_the_selected_search_text_and_pastes_no_entry() {
        let (mut rt, ops) = recording();
        let clipboard = rune::clipboard::memory();
        rt.use_clipboard(&clipboard);
        search(&mut rt, "rune");
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Command('c'), CMD);
        assert_eq!(clipboard.text().map(|text| text.as_str().to_owned()), Some("rune".to_owned()));
        assert!(sent(&ops).is_empty());
        assert_eq!(rt.state.phase, Phase::Shown);
    }

    #[test]
    fn keys_that_edit_the_search_text_never_reach_the_history() {
        let alt = Mods { alt: true, ..Mods::default() };
        let shift_cmd = Mods { cmd: true, shift: true, ..Mods::default() };
        let cases: [(&str, Vec<(Key, Mods)>, &str); 5] = [
            ("⇧← twice selects the last two letters", vec![(Key::Left, SHIFT), (Key::Left, SHIFT)], "ruX"),
            ("⌥← moves to the start of the word", vec![(Key::Left, alt)], "Xrune"),
            ("⇧⌘← selects to the start", vec![(Key::Left, shift_cmd)], "X"),
            ("⌘⌫ deletes the selected text", vec![(Key::Command('a'), CMD), (Key::Backspace, CMD)], "X"),
            ("forward delete before the end deletes a letter", vec![(Key::Left, alt), (Key::Delete, Mods::default())], "Xune"),
        ];
        for (how, keys, expected) in cases {
            let (mut rt, ops) = recording();
            search(&mut rt, "rune");
            for (pressed, mods) in keys {
                key(&mut rt, pressed, mods);
            }
            search(&mut rt, "X");
            assert_eq!(rt.state.query.text, expected, "{how}");
            assert!(sent(&ops).is_empty(), "{how}: nothing reached the history");
            assert_eq!(rt.state.entries.len(), history().len(), "{how}: no card went");
        }
    }

    fn hold(rt: &mut Runtime<Ui>, pressed: Key, mods: Mods, repeats: usize) {
        key(rt, pressed.clone(), mods);
        for _ in 0..repeats {
            rt.repeat_key(KeyEvent { key: pressed.clone(), mods });
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn holding_a_delete_key_after_it_emptied_the_search_never_deletes_a_card() {
        let alt = Mods { alt: true, ..Mods::default() };
        let cases: [(&str, (Key, Mods), (Key, Mods)); 2] = [
            ("⌘⌫ on the selected search", (Key::Command('a'), CMD), (Key::Backspace, CMD)),
            ("fn⌫ from the start of the search", (Key::Left, alt), (Key::Delete, Mods::default())),
        ];
        for (how, (before, before_mods), (held, held_mods)) in cases {
            let (mut rt, ops) = recording();
            search(&mut rt, "rune");
            key(&mut rt, before, before_mods);
            hold(&mut rt, held, held_mods, 8);
            assert_eq!(rt.state.query.text, "", "{how}");
            assert!(sent(&ops).is_empty(), "{how}: nothing reached the history");
            assert_eq!(rt.state.entries.len(), history().len(), "{how}: no card went");
        }
    }

    #[test]
    fn holding_cmd_backspace_keeps_the_bulk_delete_question() {
        let (mut rt, ops) = recording();
        key(&mut rt, Key::Command('a'), CMD);
        hold(&mut rt, Key::Backspace, CMD, 4);
        assert_eq!(rt.state.confirm, Some(Confirm::Delete));
        assert!(sent(&ops).is_empty());
    }

    #[test]
    fn selecting_search_text_leaves_the_selected_card_to_paste() {
        let (mut rt, ops) = recording();
        search(&mut rt, "rune");
        key(&mut rt, Key::Right, Mods::default());
        key(&mut rt, Key::Left, SHIFT);
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Enter, Mods::default());
        assert_eq!(sent(&ops), vec![Op::Paste { id: 2, plain: false, keystroke: true }]);
    }

    #[test]
    fn moving_to_a_card_after_selecting_search_text_gives_cmd_c_back_to_the_cards() {
        let copy = |id| Op::Paste { id, plain: false, keystroke: false };
        let cases: [(&str, Box<dyn Fn(&mut Runtime<Ui>)>, Op); 3] = [
            ("→", Box::new(|rt| key(rt, Key::Right, Mods::default())), copy(2)),
            ("a click", Box::new(|rt| click(rt, 7, Mods::default())), copy(7)),
            ("a right-click", Box::new(|rt| {
                rt.update(|s, tx| open_card_menu(s, 9, (10.0, 10.0), tx));
                rt.frame(1.0 / 60.0);
                rt.resolve_popup(None).unwrap();
                rt.frame(1.0 / 60.0);
            }), copy(9)),
        ];
        for (how, act, expected) in cases {
            let (mut rt, ops) = recording();
            search(&mut rt, "rune");
            key(&mut rt, Key::Command('a'), CMD);
            act(&mut rt);
            key(&mut rt, Key::Command('c'), CMD);
            assert_eq!(sent(&ops), vec![expected], "{how}");
        }
    }

    #[test]
    fn escape_drops_the_question_then_the_marks_then_the_search() {
        let mut rt = runtime();
        key(&mut rt, Key::Text("a".into()), Mods::default());
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Delete, Mods::default());
        let before = rt.state.entries.len();
        key(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.confirm.is_none() && !rt.state.marked.is_empty());
        key(&mut rt, Key::Escape, Mods::default());
        assert!(rt.state.marked.is_empty());
        assert_eq!(rt.state.query.text, "a");
        assert_eq!(rt.state.entries.len(), before);
        key(&mut rt, Key::Escape, Mods::default());
        assert_eq!(rt.state.query.text, "");
        assert_eq!(rt.state.phase, Phase::Shown);
    }

    #[test]
    fn a_bulk_delete_never_reaches_cards_the_filter_hides() {
        let (mut rt, ops) = recording();
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Tab, Mods::default());
        assert!(rt.state.marked.is_empty(), "switching the filter drops the marks");
        rt.update(|s, tx| set_filter(s, Filter::Links, tx));
        rt.frame(1.0 / 60.0);
        let links = listed_ids(&rt);
        assert!(links.len() > 1);
        let others = rt.state.entries.len() - links.len();
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Backspace, CMD);
        key(&mut rt, Key::Enter, Mods::default());
        assert_eq!(rt.state.entries.len(), others);
        assert!(rt.state.entries.iter().all(|e| !links.contains(&e.id)));
        assert_eq!(sent(&ops), vec![Op::Delete(vec![2, 7])], "only the listed links reach the history");
    }

    #[test]
    fn moving_with_the_arrows_leaves_the_marks_behind() {
        let mut rt = runtime();
        key(&mut rt, Key::Command('a'), CMD);
        key(&mut rt, Key::Right, Mods::default());
        assert!(rt.state.marked.is_empty());
        assert_eq!(rt.state.chosen().len(), 1);
    }

    #[test]
    fn cmd_click_toggles_cards_and_shift_click_marks_a_range() {
        let mut rt = runtime();
        let ids = listed_ids(&rt);
        click(&mut rt, ids[2], CMD);
        assert_eq!(rt.state.chosen(), vec![ids[0], ids[2]], "⌘-click adds to the selected card");
        click(&mut rt, ids[0], CMD);
        assert!(rt.state.marked.is_empty() && rt.state.chosen() == vec![ids[2]], "and takes cards out again");
        click(&mut rt, ids[5], SHIFT);
        assert_eq!(rt.state.chosen(), ids[2..=5].to_vec());
        click(&mut rt, ids[1], Mods::default());
        assert_eq!(rt.state.chosen(), vec![ids[1]], "a plain click selects one card again");
    }

    #[test]
    fn pinning_many_pins_them_all_unless_all_are_pinned() {
        let mut rt = runtime();
        let ids = listed_ids(&rt);
        click(&mut rt, ids[3], SHIFT);
        key(&mut rt, Key::Command('p'), CMD);
        let pinned = |rt: &Runtime<Ui>, id: i64| rt.state.entries.iter().find(|e| e.id == id).unwrap().pinned;
        assert!(ids[..=3].iter().all(|&id| pinned(&rt, id)));
        key(&mut rt, Key::Command('p'), CMD);
        assert!(ids[..=3].iter().all(|&id| !pinned(&rt, id)));
    }

    #[test]
    fn the_more_button_opens_a_menu_whose_picks_act_on_the_shelf() {
        let mut rt = runtime();
        let (x, y) = rt.find("more").expect("the ⋯ button is in the header");
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        let menu = rt.popup_menu().expect("a menu opened").clone();
        assert!(menu_ids(&menu).contains(&"select-all"));
        rt.resolve_popup(Some("select-all")).unwrap();
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.marked.len(), rt.state.entries.len());
    }

    #[test]
    fn the_more_menu_brings_back_a_menu_bar_icon_hidden_from_its_own_menu() {
        let mut rt = runtime();
        rt.update(|s, _| set_menu_bar_icon(s, false));
        rt.update(open_more_menu);
        rt.frame(1.0 / 60.0);
        let menu = rt.popup_menu().expect("a menu opened").clone();
        assert!(menu_ids(&menu).contains(&"menu-bar-icon"));
        rt.resolve_popup(Some("menu-bar-icon")).unwrap();
        rt.frame(1.0 / 60.0);
        assert!(rt.state.menu_bar_icon);
    }

    #[test]
    fn clearing_from_the_shelf_asks_first_and_keeps_pinned_entries() {
        let (mut rt, ops) = recording();
        rt.update(|s, tx| on_menu_pick(s, Some("clear"), tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.confirm, Some(Confirm::Clear));
        assert!(sent(&ops).is_empty(), "nothing is cleared before ↩");
        key(&mut rt, Key::Enter, Mods::default());
        assert_eq!(sent(&ops), vec![Op::Clear]);
        let left: Vec<i64> = rt.state.entries.iter().map(|e| e.id).collect();
        assert_eq!(left, vec![5]);
    }

    #[test]
    fn a_menu_pick_after_the_shelf_closed_does_nothing() {
        let mut rt = runtime();
        rt.update(close);
        rt.frame(1.0 / 60.0);
        rt.update(|s, tx| on_menu_pick(s, Some("clear"), tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.confirm.is_none());
    }

    #[test]
    fn a_right_click_on_an_unmarked_card_chooses_it_alone() {
        let mut rt = runtime();
        let ids = listed_ids(&rt);
        key(&mut rt, Key::Command('a'), CMD);
        let id = ids[0];
        rt.update(move |s, tx| open_card_menu(s, id, (10.0, 10.0), tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.chosen().len(), ids.len(), "a marked card keeps the marks");
        rt.resolve_popup(None).unwrap();
        key(&mut rt, Key::Escape, Mods::default());
        let id = ids[4];
        rt.update(move |s, tx| open_card_menu(s, id, (10.0, 10.0), tx));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.chosen(), vec![ids[4]]);
        assert!(rt.popup_menu().is_some());
    }

    #[test]
    fn a_right_click_on_a_card_opens_its_menu_and_the_keys_still_work() {
        let mut rt = runtime();
        let ids = listed_ids(&rt);
        let (x, y) = rt.find(&card_key(ids[2])).expect("the third card is built");
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.selected, 2, "the right-clicked card is selected");
        let menu = rt.popup_menu().expect("the card's menu opened").clone();
        let items = menu_ids(&menu);
        assert!(["paste", "paste-plain", "delete"].iter().all(|id| items.contains(id)), "the card's menu offers its actions: {items:?}");
        rt.resolve_popup(None).unwrap();
        rt.frame(1.0 / 60.0);
        key(&mut rt, Key::Right, Mods::default());
        assert_eq!(rt.state.selected, 3, "the keys still reach the shelf after the menu");
        key(&mut rt, Key::Text("x".into()), Mods::default());
        assert_eq!(rt.state.query.text, "x", "and typing still searches");
    }

    fn long_history(count: usize) -> Runtime<Ui> {
        let mut rt = runtime();
        let base = rt.state.entries.clone();
        rt.state.entries = (0..count).map(|i| { let mut e = base[i % base.len()].clone(); e.id = i as i64 + 1; e.thumb = None; e }).collect();
        rt.frame(1.0 / 60.0);
        rt
    }

    fn built(rt: &Runtime<Ui>, id: i64) -> bool {
        rt.presented(&card_key(id)).is_some()
    }

    #[test]
    fn only_the_cards_near_the_viewport_are_built() {
        let mut rt = long_history(300);
        assert!(built(&rt, 1) && built(&rt, 5));
        assert!(!built(&rt, 40) && !built(&rt, 300));
        // Jumping to the end scrolls there and builds the last cards instead.
        key(&mut rt, Key::End, Mods::default());
        for _ in 0..240 { rt.frame(1.0 / 120.0); }
        assert_eq!(rt.state.selected, 299);
        assert!(built(&rt, 300) && built(&rt, 296), "the last cards are built");
        assert!(!built(&rt, 1), "the first cards are gone");
        let [x, _, w, _] = rt.presented(&card_key(300)).unwrap().0;
        assert!(x >= 0.0 && x + w <= 1280.0, "the selected card is on screen: {x}..{}", x + w);
        // And back, a card at a time.
        for _ in 0..12 { key(&mut rt, Key::Left, Mods::default()); }
        for _ in 0..120 { rt.frame(1.0 / 120.0); }
        let [x, _, w, _] = rt.presented(&card_key(288)).unwrap().0;
        assert!(x >= 0.0 && x + w <= 1280.0, "the selected card is on screen: {x}..{}", x + w);
    }
}
