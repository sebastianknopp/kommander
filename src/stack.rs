// The quick folder's stack: the latest files of one folder (Downloads
// unless changed in Preferences), shown as a column rising from the entry
// at the bottom of the favourites sidebar, newest at the bottom, like the
// Downloads stack in the Mac's Dock. F9 opens it from anywhere.
// SPDX-License-Identifier: GPL-3.0-or-later
//
// First which folder and which files, then how the stack opens, then the
// stack on screen: a popover without a card of its own, whose rows are
// placed by hand (layout.rs) so they can unfold upwards out of the entry.
// In it Up and Down move, Enter opens the file with its app (a folder, and
// the top row, in the active panel), F5 and F6 copy or move it into the
// active panel's folder, Escape or F9 closes. A file can be dragged out
// of it like one from a panel, and a right-click (or the Menu key) shows
// the panels' menu for it, whose keys (F2, F3, F4, Delete, Ctrl+C…) work
// on the row under the cursor too; window.rs does what the rows ask for.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib, graphene, gsk};

use crate::dialogs::{self, label};
use crate::layout::{self, FnLayout, Measured};
use crate::listings;
use crate::menu::Command;
use crate::ops::transfer::Kind;
use crate::panel;
use crate::report::{self, Problem};
use crate::sidebar;

/// How many files the stack shows at most.
pub const MAX_ROWS: usize = 10;

/// The folder the stack shows unless another is set in Preferences: the
/// user's Downloads folder, or "Downloads" in the home folder where the
/// system names none.
pub fn default_folder() -> gio::File {
    let path = glib::user_special_dir(glib::UserDirectory::Downloads)
        .unwrap_or_else(|| glib::home_dir().join("Downloads"));
    gio::File::for_path(path)
}

/// The folder of the `quick-folder` setting (a URI), or the default one.
pub fn folder_for(setting: Option<&str>) -> gio::File {
    match setting {
        Some(uri) if !uri.is_empty() => gio::File::for_uri(uri),
        _ => default_folder(),
    }
}

/// The setting for `folder`: None if it is the default folder, else its URI.
pub fn setting_for(folder: &gio::File) -> Option<String> {
    if folder.equal(&default_folder()) { None } else { Some(folder.uri().to_string()) }
}

/// `folder` as Preferences shows it: a local path with the home folder as
/// "~" (short, so that the folder's own name at the end is not what gets
/// cut off), anything else by its address.
pub fn folder_text(folder: &gio::File) -> String {
    with_tilde(&folder.parse_name(), &glib::home_dir().to_string_lossy())
}

fn with_tilde(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') && !home.is_empty() => format!("~{rest}"),
        _ => path.into(),
    }
}

/// When a file last "arrived": the newest of its three times (seconds since
/// 1970). Linux keeps no "date added" as the Mac does; the time of the last
/// change to the file's entry (`changed`) also moves when a file is moved
/// or renamed into the folder, the time of creation covers downloads that
/// keep the date of the original. A time of 0 or less counts as unknown
/// (GIO gives 0 for a time the file system does not keep).
pub fn newest_time(modified: Option<i64>, created: Option<i64>, changed: Option<i64>) -> Option<i64> {
    [modified, created, changed].into_iter().flatten().filter(|time| *time > 0).max()
}

/// Whether `name` is a download still under way: Firefox's ".part" and
/// Chromium's ".crdownload" (any case).
pub fn unfinished(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".part") || lower.ends_with(".crdownload")
}

/// One entry of the folder, as `latest` needs it; `item` is whatever the
/// caller wants back.
pub struct Candidate<T> {
    pub name: String,
    pub hidden: bool,
    pub newest: Option<i64>,
    pub item: T,
}

/// The `count` latest of `candidates`, oldest first (the stack's rows from
/// the top down, so the newest is the bottom row). Hidden files and
/// unfinished downloads are left out. Files without any time count as the
/// oldest; equal times are ordered by name, so the order never jumps.
pub fn latest<T>(candidates: Vec<Candidate<T>>, count: usize) -> Vec<T> {
    let mut shown: Vec<Candidate<T>> =
        candidates.into_iter().filter(|c| !c.hidden && !unfinished(&c.name)).collect();
    // None sorts before every Some, so files without a time come first (oldest).
    shown.sort_by(|a, b| a.newest.cmp(&b.newest).then_with(|| a.name.cmp(&b.name)));
    let skip = shown.len().saturating_sub(count);
    shown.into_iter().skip(skip).map(|c| c.item).collect()
}

// --- How the stack opens ---

/// The opening takes this long (milliseconds). All rows leave the entry at
/// once, each for its own place and each with the same share of its way
/// behind it, so they unfold like a fan and none ever passes over another
/// (rows setting off one after another did, and it looked jumbled).
const OPEN_MS: u32 = 260;
/// The stack is see-through at first and solid after this share of the
/// opening: as one piece, so no row shows through another.
const SOLID_AFTER: f64 = 0.35;
/// Closing: all rows sink a little and fade together.
const CLOSE_MS: u32 = 110;
const SINK: f64 = 10.0;
/// Room above the top row for the swing (pixels), and what the swing is
/// measured against: once unfolded, the stack as a whole goes some 3% of
/// this past its place and settles (the soft bounce). As a whole, so that
/// no gaps open between its rows.
const HEADROOM: i32 = 12;
const SWING_REACH: f64 = 200.0;

/// How far the opening has come after the share `time` of it: 0 folded
/// into the entry, 1 unfolded, some 3% past that on the way ("ease out
/// back" with a small swing).
fn risen(time: f64) -> f64 {
    const SWING: f64 = 0.9;
    let left = time - 1.0;
    1.0 + (SWING + 1.0) * left.powi(3) + SWING * left.powi(2)
}

/// Where the row that belongs at `place` is (its upper edge, in pixels)
/// when the share `time` of the opening is over; `bottom` is the lower
/// edge the rows come out of.
fn rising_y(place: f64, bottom: f64, time: f64) -> f64 {
    let gone = risen(time);
    place + (bottom - place) * (1.0 - gone.min(1.0)) - (gone - 1.0).max(0.0) * SWING_REACH
}

/// Where the rows are on their way, read by the layout.
#[derive(Clone, Copy)]
enum Motion {
    /// Opening: the share of the opening that is over.
    Rising(f64),
    /// Closing: how much of the rows is left (1 to 0).
    Sinking(f64),
}

// --- Reading the folder ---

/// What the stack needs of each file: nothing that opens it (the icon goes
/// by the name, as in the panels), and all three times (see `newest_time`).
const ATTRIBUTES: &str = "standard::name,standard::display-name,standard::type,\
standard::fast-content-type,standard::is-hidden,standard::is-backup,\
time::modified,time::created,time::changed";

/// A folder not read by then shows the stack with "Reading…" until it is,
/// as a panel shows its spinner.
const WAIT: Duration = Duration::from_millis(300);

/// One of the latest files.
struct Latest {
    file: gio::File,
    info: gio::FileInfo,
    newest: Option<i64>,
}

/// What was read of the folder.
struct Read {
    /// Its latest files, oldest first.
    latest: Vec<Latest>,
    /// The names of everything in it, hidden files included (Rename… and
    /// Compress… must not take a name that is there already).
    names: HashSet<String>,
}

/// The latest files of `folder`. Asked of GIO without blocking, so a share
/// or a sleeping disk only delays the stack.
async fn read(folder: &gio::File) -> Result<Read, glib::Error> {
    let entries = folder
        .enumerate_children_future(ATTRIBUTES, gio::FileQueryInfoFlags::NONE, glib::Priority::DEFAULT)
        .await?;
    let mut candidates = Vec::new();
    let mut names = HashSet::new();
    loop {
        let infos = entries.next_files_future(200, glib::Priority::DEFAULT).await?;
        if infos.is_empty() {
            break;
        }
        for info in infos {
            let file = folder.child(info.name());
            names.insert(info.display_name().to_string());
            names.insert(info.name().to_string_lossy().into_owned());
            // Where the icon and the opening code look for the file, as in
            // the panels' listings (GtkDirectoryList sets it there).
            info.set_attribute_object("standard::file", &file);
            // (Asked this way, a file system that keeps no such time or
            // flag gives 0 or false instead of a warning.)
            let time = |name: &str| info.has_attribute(name).then(|| info.attribute_uint64(name) as i64);
            let newest = newest_time(time("time::modified"), time("time::created"), time("time::changed"));
            candidates.push(Candidate {
                name: info.name().to_string_lossy().into_owned(),
                hidden: info.boolean("standard::is-hidden") || info.boolean("standard::is-backup"),
                newest,
                item: Latest { file, info, newest },
            });
        }
    }
    Ok(Read { latest: latest(candidates, MAX_ROWS), names })
}

// --- The stack on screen ---

/// What Enter or a click on a row asks for.
#[derive(Clone)]
enum Act {
    /// The top row and folders: the active panel goes there.
    GoTo(gio::File),
    /// A file: opened with its app.
    Open(gio::File, gio::FileInfo),
}

struct Row {
    button: gtk::Button,
    act: Act,
    /// The row's file or folder with its entry in the folder: what F5 and
    /// F6 copy or move and what the menu is for (the top row has none, it
    /// stands for the quick folder itself).
    entry: Option<(gio::File, gio::FileInfo)>,
}

/// A file picked in the stack for one of the menu's commands.
#[derive(Clone)]
pub struct Picked {
    pub file: gio::File,
    /// Its entry in the folder (name, type), as the panels' rows have it.
    pub info: gio::FileInfo,
    /// The names of everything in its folder.
    pub names: Rc<HashSet<String>>,
}

/// What the stack shows under its top row.
enum Content {
    Files(Read),
    /// One line instead of files ("Reading…", "No files here yet").
    Note(&'static str),
}

/// The stack while it is on screen.
struct Shown {
    popover: gtk::Popover,
    /// Holds the rows; `place_rows` puts them where `motion` says.
    column: gtk::Box,
    rows: Vec<Row>,
    names: Rc<HashSet<String>>,
    /// The row whose menu is open: it keeps the cursor's look meanwhile
    /// (the keys are the menu's then) and gets the cursor back after.
    menu_row: Option<gtk::Button>,
    motion: Rc<Cell<Motion>>,
    /// The opening or closing under way, kept so it can be stopped.
    animation: Option<adw::TimedAnimation>,
    closing: bool,
}

type Callback<T> = RefCell<Option<Rc<dyn Fn(T)>>>;

pub struct Stack {
    shown: RefCell<Option<Shown>>,
    /// Counts the openings: what was read for an earlier one is dropped.
    opening: Cell<u32>,
    on_open: Callback<(gio::File, gio::FileInfo)>,
    on_go_to: Callback<gio::File>,
    on_transfer: Callback<(gio::File, Kind)>,
    on_menu: Callback<(Picked, gtk::Widget, gdk::Rectangle)>,
    on_command: Callback<(Picked, Command)>,
    on_closed: Callback<()>,
}

impl Stack {
    pub fn new() -> Rc<Self> {
        Rc::new(Stack {
            shown: RefCell::default(),
            opening: Cell::new(0),
            on_open: RefCell::default(),
            on_go_to: RefCell::default(),
            on_transfer: RefCell::default(),
            on_menu: RefCell::default(),
            on_command: RefCell::default(),
            on_closed: RefCell::default(),
        })
    }

    /// Calls `f` with a file (and its entry in the folder) to open with its app.
    pub fn connect_open(&self, f: impl Fn((gio::File, gio::FileInfo)) + 'static) {
        self.on_open.replace(Some(Rc::new(f)));
    }

    /// Calls `f` with a folder for the active panel to go to.
    pub fn connect_go_to(&self, f: impl Fn(gio::File) + 'static) {
        self.on_go_to.replace(Some(Rc::new(f)));
    }

    /// Calls `f` with a file to copy or move into the active panel's folder.
    pub fn connect_transfer(&self, f: impl Fn((gio::File, Kind)) + 'static) {
        self.on_transfer.replace(Some(Rc::new(f)));
    }

    /// Calls `f` to show the panels' menu for a file: on the widget,
    /// pointing at the rectangle in it.
    pub fn connect_menu(&self, f: impl Fn((Picked, gtk::Widget, gdk::Rectangle)) + 'static) {
        self.on_menu.replace(Some(Rc::new(f)));
    }

    /// Calls `f` with a file and the menu's command to run on it (chosen
    /// in the menu, or by its key).
    pub fn connect_command(&self, f: impl Fn((Picked, Command)) + 'static) {
        self.on_command.replace(Some(Rc::new(f)));
    }

    /// Calls `f` when the stack has closed, before what a row asked for:
    /// the keys go back to the panel there.
    pub fn connect_closed(&self, f: impl Fn(()) + 'static) {
        self.on_closed.replace(Some(Rc::new(f)));
    }

    pub fn is_open(&self) -> bool {
        self.shown.borrow().is_some()
    }

    /// Reads `folder` and shows its latest files rising from the spot `at`
    /// in `anchor`.
    pub fn open(self: &Rc<Self>, anchor: &impl IsA<gtk::Widget>, at: gdk::Rectangle, folder: &gio::File) {
        self.dismiss();
        let opening = self.opening.get().wrapping_add(1);
        self.opening.set(opening);
        let anchor: gtk::Widget = anchor.clone().upcast();

        let weak = Rc::downgrade(self);
        let (slow_anchor, slow_folder) = (anchor.clone(), folder.clone());
        glib::timeout_add_local_once(WAIT, move || {
            if let Some(stack) = weak.upgrade()
                && stack.opening.get() == opening
                && !stack.is_open()
            {
                stack.show(&slow_anchor, at, &slow_folder, Content::Note(dialogs::STACK_READING));
            }
        });

        let weak = Rc::downgrade(self);
        let folder = folder.clone();
        glib::spawn_future_local(async move {
            let result = read(&folder).await;
            let Some(stack) = weak.upgrade() else {
                return;
            };
            // Closed meanwhile, or opened again.
            if stack.opening.get() != opening {
                return;
            }
            match result {
                Ok(read) if read.latest.is_empty() => {
                    stack.show(&anchor, at, &folder, Content::Note(dialogs::STACK_EMPTY))
                }
                Ok(read) => stack.show(&anchor, at, &folder, Content::Files(read)),
                Err(error) => {
                    stack.dismiss();
                    stack.opening.set(opening.wrapping_add(1));
                    let name = folder_name(&folder);
                    let summary = dialogs::stack_unreadable(&name, &dialogs::reason(&error));
                    report::show(
                        &anchor,
                        Problem::new(&summary, dialogs::attempt::READ_QUICK_FOLDER)
                            .file(label::FOLDER, &folder)
                            .error(&error),
                    );
                }
            }
        });
    }

    /// Closes the stack: its rows sink and fade, then it is gone.
    pub fn close(self: &Rc<Self>) {
        let column = {
            let mut shown = self.shown.borrow_mut();
            let Some(shown) = shown.as_mut() else {
                return;
            };
            if std::mem::replace(&mut shown.closing, true) {
                return;
            }
            if let Some(animation) = shown.animation.take() {
                animation.pause();
            }
            shown.column.clone()
        };
        let animation = self.animate(&column, 1.0, 0.0, CLOSE_MS, Motion::Sinking);
        let weak = Rc::downgrade(self);
        animation.connect_done(move |_| {
            if let Some(stack) = weak.upgrade() {
                stack.dismiss();
            }
        });
        if let Some(shown) = self.shown.borrow_mut().as_mut() {
            shown.animation = Some(animation.clone());
        }
        // (Not while `shown` is borrowed: with the system's animations off
        // it is done at once.)
        animation.play();
    }

    /// Takes the stack off the screen at once.
    fn dismiss(&self) {
        let popover = self.shown.borrow().as_ref().map(|shown| shown.popover.clone());
        if let Some(popover) = popover {
            popover.popdown();
        }
    }

    /// The popover has closed (by us, by Escape, or by a click beside it).
    fn closed(&self, popover: &gtk::Popover) {
        let ours = self.shown.borrow().as_ref().is_some_and(|shown| &shown.popover == popover);
        if !ours {
            return;
        }
        // A menu still open on one of its rows goes with it.
        crate::menu::close();
        if let Some(shown) = self.shown.take()
            && let Some(animation) = shown.animation
        {
            animation.pause();
        }
        // What is still being read is not wanted any more.
        self.opening.set(self.opening.get().wrapping_add(1));
        // GTK would hand the keys to whatever the stack hangs on; they
        // belong to the panel (window.rs), and are given there right now,
        // which also calls GTK's own move off.
        self.emit(&self.on_closed, ());
    }

    fn emit<T>(&self, callback: &Callback<T>, value: T) {
        let callback = callback.borrow().clone();
        if let Some(callback) = callback {
            callback(value);
        }
    }

    /// Shows `content` under the top row: in a new popover on `anchor`, or
    /// in the one already up (the folder took long, "Reading…" is showing).
    fn show(self: &Rc<Self>, anchor: &gtk::Widget, at: gdk::Rectangle, folder: &gio::File, content: Content) {
        let already_up = self.is_open();
        if !already_up {
            // An anchor that went away meanwhile (the window closing).
            if !anchor.is_mapped() {
                return;
            }
            self.build(anchor, at);
        }
        let Some((column, popover)) =
            self.shown.borrow().as_ref().map(|shown| (shown.column.clone(), shown.popover.clone()))
        else {
            return;
        };
        while let Some(child) = column.first_child() {
            column.remove(&child);
        }

        // The top row leads to the folder itself, as "Open in Finder" does.
        let mut rows = Vec::new();
        let name = folder_name(folder);
        let open_icon: gio::Icon = gio::ThemedIcon::new("folder-open-symbolic").upcast();
        let top = row_button(&open_icon, &dialogs::stack_open_folder(&name), None);
        top.add_css_class("stack-folder");
        rows.push(Row { button: top, act: Act::GoTo(folder.clone()), entry: None });
        let mut note = None;
        let mut names = HashSet::new();
        match content {
            Content::Files(read) => {
                names = read.names;
                for Latest { file, info, newest } in read.latest {
                    let name = info
                        .attribute_string(gio::FILE_ATTRIBUTE_STANDARD_DISPLAY_NAME)
                        .map_or_else(|| info.name().to_string_lossy().into_owned(), |name| name.to_string());
                    let age = newest
                        .and_then(|seconds| glib::DateTime::from_unix_local(seconds).ok())
                        .map(|date| panel::format_date(&date));
                    let icon = listings::icon_for(&info);
                    let button = row_button(&icon, &name, age.as_deref());
                    self.make_draggable(&button, &file, &icon);
                    let act = if info.file_type() == gio::FileType::Directory {
                        Act::GoTo(file.clone())
                    } else {
                        Act::Open(file.clone(), info.clone())
                    };
                    rows.push(Row { button, act, entry: Some((file, info)) });
                }
            }
            Content::Note(text) => {
                note = Some(gtk::Label::builder().label(text).xalign(0.0).css_classes(["stack-note"]).build());
            }
        }
        for (index, row) in rows.iter().enumerate() {
            let weak = Rc::downgrade(self);
            row.button.connect_clicked(move |_| {
                if let Some(stack) = weak.upgrade() {
                    stack.act(index);
                }
            });
            // A right-click on a file: the panels' menu for it.
            if row.entry.is_some() {
                let click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
                let weak = Rc::downgrade(self);
                click.connect_pressed(move |gesture, _, x, y| {
                    gesture.set_state(gtk::EventSequenceState::Claimed);
                    if let Some(stack) = weak.upgrade() {
                        stack.ask_for_menu(index, Some((x, y)));
                    }
                });
                row.button.add_controller(click);
            }
            column.append(&row.button);
        }
        if let Some(note) = &note {
            column.append(note);
        }
        // The bottom row says so to the CSS, for a look that draws a line
        // around the whole stack (":last-child" would not do: a menu open
        // on a row hangs on the column too, after the rows).
        match (&note, rows.last()) {
            (Some(note), _) => note.add_css_class("stack-last"),
            (None, Some(row)) => row.button.add_css_class("stack-last"),
            (None, None) => {}
        }

        // The cursor starts on the newest file, the bottom row.
        let cursor = rows.last().map(|row| row.button.clone());
        if let Some(shown) = self.shown.borrow_mut().as_mut() {
            shown.rows = rows;
            shown.names = Rc::new(names);
            if let Some(animation) = shown.animation.take() {
                animation.pause();
            }
            shown.motion.set(Motion::Rising(0.0));
        }
        if already_up {
            // Grown from "Reading…" to the files, it needs its new size at
            // once: GTK (since 4.24) closes a popover it finds smaller than
            // what it holds, and gives one its size by itself only where
            // the widget it hangs on leaves the layout to GTK.
            popover.present();
        } else {
            popover.popup();
        }
        fade(&column, Motion::Rising(0.0));
        if let Some(cursor) = cursor {
            cursor.grab_focus();
        }
        let animation = self.animate(&column, 0.0, 1.0, OPEN_MS, Motion::Rising);
        if let Some(shown) = self.shown.borrow_mut().as_mut() {
            shown.animation = Some(animation.clone());
        }
        animation.play();
    }

    /// The popover, empty, hung on `anchor` above the spot `at`.
    fn build(self: &Rc<Self>, anchor: &gtk::Widget, at: gdk::Rectangle) {
        let motion = Rc::new(Cell::new(Motion::Rising(0.0)));
        let column = gtk::Box::builder().css_classes(["stack-rows"]).build();
        let placed = motion.clone();
        column.set_layout_manager(Some(FnLayout::new(measure_rows, move |column, width, height, _| {
            place_rows(column, width, height, placed.get());
        })));
        // Rows on their way up come out from behind the lower edge.
        column.set_overflow(gtk::Overflow::Hidden);

        // The pointer takes the cursor along, as in a menu, so there is
        // one highlighted row and not two. Only a pointer that really
        // moved: while rows move under a resting one, GTK reports it
        // again and again at the same spot, and the cursor would jump from
        // row to row as they pass.
        let pointer = gtk::EventControllerMotion::new();
        let seen_at = Rc::new(Cell::new(None::<(f64, f64)>));
        let (weak, seen) = (Rc::downgrade(self), seen_at.clone());
        pointer.connect_motion(move |_, x, y| {
            // (A pointer in the menu open on a row is the menu's.)
            if crate::menu::is_open() {
                return;
            }
            let before = seen.replace(Some((x, y)));
            let moved = before.is_some_and(|(was_x, was_y)| (was_x - x).abs() >= 1.0 || (was_y - y).abs() >= 1.0);
            if moved && let Some(stack) = weak.upgrade() {
                stack.point_at(x, y);
            }
        });
        pointer.connect_leave(move |_| seen_at.set(None));
        column.add_controller(pointer);

        let popover = gtk::Popover::builder()
            .child(&column)
            .has_arrow(false)
            .position(gtk::PositionType::Top)
            .halign(gtk::Align::Start)
            .build();
        popover.add_css_class("stack");
        popover.set_parent(anchor);
        popover.set_pointing_to(Some(&at));

        // Before the popover's own keys (Escape would close it at once,
        // the arrows walk its buttons their own way).
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            weak.upgrade().map_or(glib::Propagation::Proceed, |stack| stack.key(key, modifiers))
        });
        popover.add_controller(keys);

        let weak = Rc::downgrade(self);
        popover.connect_closed(move |popover| {
            if let Some(stack) = weak.upgrade() {
                stack.closed(popover);
            }
            // Taken off its anchor once GTK is done with it, as the
            // right-click menus are.
            let popover = popover.clone();
            glib::idle_add_local_once(move || {
                if popover.parent().is_some() {
                    popover.unparent();
                }
            });
        });

        self.shown.replace(Some(Shown {
            popover,
            column,
            rows: Vec::new(),
            names: Rc::default(),
            menu_row: None,
            motion,
            animation: None,
            closing: false,
        }));
    }

    /// Runs the rows from `from` to `to` in `milliseconds`: each step is
    /// noted for the layout as `motion` and the rows placed again.
    fn animate(
        &self,
        column: &gtk::Box,
        from: f64,
        to: f64,
        milliseconds: u32,
        motion: fn(f64) -> Motion,
    ) -> adw::TimedAnimation {
        let current = self.shown.borrow().as_ref().map(|shown| shown.motion.clone());
        let weak = column.downgrade();
        let target = adw::CallbackAnimationTarget::new(move |value| {
            let (Some(column), Some(current)) = (weak.upgrade(), current.as_ref()) else {
                return;
            };
            current.set(motion(value));
            fade(&column, motion(value));
            column.queue_allocate();
        });
        // The pace is worked out in `risen`.
        adw::TimedAnimation::builder()
            .widget(column)
            .value_from(from)
            .value_to(to)
            .duration(milliseconds)
            .easing(adw::Easing::Linear)
            .target(&target)
            .build()
    }

    /// The pointer moved to `x`, `y` in the column: the row there gets the
    /// cursor.
    fn point_at(&self, x: f64, y: f64) {
        let under = {
            let shown = self.shown.borrow();
            let Some(shown) = shown.as_ref().filter(|shown| !shown.closing) else {
                return;
            };
            let point = graphene::Point::new(x as f32, y as f32);
            shown
                .rows
                .iter()
                .find(|row| row.button.compute_bounds(&shown.column).is_some_and(|bounds| bounds.contains_point(&point)))
                .map(|row| row.button.clone())
        };
        if let Some(button) = under
            && !button.has_focus()
        {
            button.grab_focus();
        }
    }

    /// Lets the row `button` be dragged out with `file`: onto a panel, a
    /// favourite or another app, as a file dragged out of a panel (where
    /// it lands decides between copying and moving, see dnd.rs). The
    /// stack goes as the drag sets off, as the Mac's does.
    fn make_draggable(self: &Rc<Self>, button: &gtk::Button, file: &gio::File, icon: &gio::Icon) {
        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
        // Before the button's own click, which a drag then calls off.
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let (weak, carried) = (Rc::downgrade(self), file.clone());
        drag.connect_prepare(move |_, _, _| {
            let stack = weak.upgrade()?;
            if stack.shown.borrow().as_ref().is_none_or(|shown| shown.closing) {
                return None;
            }
            // Other apps receive this as a list of URIs ("text/uri-list").
            let files = gdk::FileList::from_array(std::slice::from_ref(&carried));
            Some(gdk::ContentProvider::for_value(&files.to_value()))
        });
        let (weak, icon) = (Rc::downgrade(self), icon.clone());
        drag.connect_drag_begin(move |_, drag| {
            // What follows the pointer is what a panel shows for one file.
            if let Ok(picture) = gtk::DragIcon::for_drag(drag).downcast::<gtk::DragIcon>() {
                picture.set_child(Some(&panel::drag_picture(&icon, 1)));
                drag.set_hotspot(-2, -2);
            }
            // In a moment, when GTK has the drag under way: from then on
            // it needs neither the row nor the stack it started from
            // (neither does Hyprland).
            let weak = weak.clone();
            glib::idle_add_local_once(move || {
                if let Some(stack) = weak.upgrade() {
                    stack.dismiss();
                }
            });
        });
        button.add_controller(drag);
    }

    /// A key pressed in the stack.
    fn key(self: &Rc<Self>, key: gdk::Key, modifiers: gdk::ModifierType) -> glib::Propagation {
        use gdk::Key;
        // The keys of the menu open on a row pass through here first.
        if crate::menu::is_open() {
            return glib::Propagation::Proceed;
        }
        let held = modifiers
            & (gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK
                | gdk::ModifierType::SHIFT_MASK);
        let modified = !held.is_empty();
        let shift = held == gdk::ModifierType::SHIFT_MASK;
        let ctrl = held == gdk::ModifierType::CONTROL_MASK;
        let ctrl_shift = held == gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK;
        let (count, cursor, closing) = {
            let shown = self.shown.borrow();
            let Some(shown) = shown.as_ref() else {
                return glib::Propagation::Proceed;
            };
            let cursor = shown.rows.iter().position(|row| row.button.has_focus());
            (shown.rows.len(), cursor, shown.closing)
        };
        // On its way out, the stack takes no more orders.
        if closing || count == 0 {
            return glib::Propagation::Stop;
        }
        let last = count - 1;
        let cursor = cursor.unwrap_or(last);
        match key {
            Key::Up | Key::KP_Up if !modified => self.put_cursor_on(cursor.saturating_sub(1)),
            Key::Down | Key::KP_Down if !modified => self.put_cursor_on((cursor + 1).min(last)),
            Key::Home | Key::KP_Home | Key::Page_Up | Key::KP_Page_Up if !modified => self.put_cursor_on(0),
            Key::End | Key::KP_End | Key::Page_Down | Key::KP_Page_Down if !modified => self.put_cursor_on(last),
            Key::F5 if !modified => self.transfer(cursor, Kind::Copy),
            Key::F6 if !modified => self.transfer(cursor, Kind::Move),
            Key::Escape | Key::F9 if !modified => self.close(),
            // The menu for the row under the cursor, and the keys its
            // items show, as in a panel.
            Key::Menu if !modified => self.ask_for_menu(cursor, None),
            Key::F10 if shift => self.ask_for_menu(cursor, None),
            Key::F2 if !modified => self.command(cursor, Command::Rename),
            Key::F3 if !modified => self.command(cursor, Command::Preview),
            Key::F4 if !modified => self.command(cursor, Command::Edit),
            Key::F8 | Key::Delete | Key::KP_Delete if !modified => self.command(cursor, Command::Trash),
            Key::F8 | Key::Delete | Key::KP_Delete if shift => self.command(cursor, Command::Delete),
            Key::c | Key::C if ctrl => self.command(cursor, Command::Copy),
            Key::x | Key::X if ctrl => self.command(cursor, Command::Cut),
            Key::c | Key::C if ctrl_shift => self.command(cursor, Command::CopyPath),
            // Enter presses the row under the cursor (a button). Space
            // would too, but marks files everywhere else; Tab and the
            // other arrows have nowhere to go.
            Key::space | Key::KP_Space | Key::Tab | Key::ISO_Left_Tab | Key::KP_Tab => {}
            Key::Left | Key::KP_Left | Key::Right | Key::KP_Right => {}
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    fn put_cursor_on(&self, index: usize) {
        let button = self.shown.borrow().as_ref().and_then(|shown| shown.rows.get(index).map(|row| row.button.clone()));
        if let Some(button) = button {
            button.grab_focus();
        }
    }

    /// Enter or a click on row `index`: the stack goes, then the row's wish
    /// is passed on.
    fn act(&self, index: usize) {
        let act = {
            let shown = self.shown.borrow();
            let Some(shown) = shown.as_ref().filter(|shown| !shown.closing) else {
                return;
            };
            shown.rows.get(index).map(|row| row.act.clone())
        };
        let Some(act) = act else {
            return;
        };
        self.dismiss();
        match act {
            Act::GoTo(folder) => self.emit(&self.on_go_to, folder),
            Act::Open(file, info) => self.emit(&self.on_open, (file, info)),
        }
    }

    /// F5 or F6 on row `index`.
    fn transfer(&self, index: usize, kind: Kind) {
        if let Some((picked, _)) = self.picked(index) {
            self.dismiss();
            self.emit(&self.on_transfer, (picked.file, kind));
        }
    }

    /// The file of row `index` with its row, if it has one (the top row
    /// has none) and the stack is not on its way out.
    fn picked(&self, index: usize) -> Option<(Picked, gtk::Button)> {
        let shown = self.shown.borrow();
        let shown = shown.as_ref().filter(|shown| !shown.closing)?;
        let row = shown.rows.get(index)?;
        let (file, info) = row.entry.clone()?;
        Some((Picked { file, info, names: shown.names.clone() }, row.button.clone()))
    }

    /// A right-click on row `index` (at `at` in the row) or the Menu key:
    /// asks for the menu for its file. The row gets the cursor, as a
    /// right-clicked row in a panel does.
    fn ask_for_menu(&self, index: usize, at: Option<(f64, f64)>) {
        let Some((picked, button)) = self.picked(index) else {
            return;
        };
        if !button.has_focus() {
            button.grab_focus();
        }
        let Some(column) = self.shown.borrow().as_ref().map(|shown| shown.column.clone()) else {
            return;
        };
        // By its key: under the start of the row's name.
        let (x, y) = at.unwrap_or((36.0, f64::from(button.height() - 1)));
        // The menu hangs on the column, not on the row: what is clicked
        // in a menu also reaches the widgets it hangs on, and a row would
        // take that for a click on itself.
        let point = graphene::Point::new(x as f32, y as f32);
        let point = button.compute_point(&column, &point).unwrap_or(point);
        let at = gdk::Rectangle::new(point.x() as i32, point.y() as i32, 1, 1);
        button.add_css_class("has-menu");
        if let Some(shown) = self.shown.borrow_mut().as_mut() {
            shown.menu_row = Some(button);
        }
        self.emit(&self.on_menu, (picked, column.upcast(), at));
    }

    /// The menu of a row has closed. Left without a choice, the stack is
    /// still up and the cursor goes back to that row (GTK would put it on
    /// the top one).
    pub fn menu_closed(&self) {
        let row = self.shown.borrow_mut().as_mut().and_then(|shown| shown.menu_row.take());
        if let Some(button) = row {
            button.remove_css_class("has-menu");
            if self.is_open() && !crate::menu::is_open() {
                button.grab_focus();
            }
        }
    }

    /// One of the menu's keys on row `index`.
    fn command(&self, index: usize, command: Command) {
        if let Some((picked, _)) = self.picked(index) {
            self.run(picked, command);
        }
    }

    /// Runs `command` on a file picked in the stack (chosen in its menu or
    /// by its key): the stack goes, then the window does it.
    pub fn run(&self, picked: Picked, command: Command) {
        self.dismiss();
        self.emit(&self.on_command, (picked, command));
    }
}

/// The name the stack calls `folder` by, as the favourites would.
pub fn folder_name(folder: &gio::File) -> String {
    sidebar::bookmark_name(&folder.uri(), None)
}

/// One row: icon, name and, for files, when it arrived. A long name is cut
/// in the middle, so its ending stays readable. (No tooltip with the whole
/// name: with the pointer moving over the rows, one flashed up after the
/// other.)
fn row_button(icon: &gio::Icon, name: &str, age: Option<&str>) -> gtk::Button {
    let content = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    content.append(&gtk::Image::from_gicon(icon));
    let label = gtk::Label::builder()
        .label(name)
        .xalign(0.0)
        .hexpand(true)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    content.append(&label);
    if let Some(age) = age {
        content.append(&gtk::Label::builder().label(age).xalign(1.0).css_classes(["stack-age", "numeric"]).build());
    }
    gtk::Button::builder().child(&content).css_classes(["flat", "stack-row"]).build()
}

/// The stack is at least and at most this wide (pixels); in between, as
/// wide as its longest name.
const MIN_WIDTH: i32 = 280;
const MAX_WIDTH: i32 = 520;

/// The column's size: as wide as its widest row within the limits, as high
/// as all rows in their places, plus the room for the swing.
fn measure_rows(column: &gtk::Widget, orientation: gtk::Orientation, for_size: i32) -> Measured {
    let rows = layout::visible_children(column);
    if orientation == gtk::Orientation::Horizontal {
        let (mut minimum, mut natural) = (0, 0);
        for row in &rows {
            let (row_minimum, row_natural, _, _) = row.measure(orientation, -1);
            minimum = minimum.max(row_minimum);
            natural = natural.max(row_natural);
        }
        let natural = natural.clamp(MIN_WIDTH, MAX_WIDTH).max(minimum);
        (minimum, natural, -1, -1)
    } else {
        let height: i32 = rows.iter().map(|row| row.measure(orientation, for_size).1).sum();
        (height + HEADROOM, height + HEADROOM, -1, -1)
    }
}

/// Puts the rows where `motion` has them: rising, each between the lower
/// edge (the entry) and its place; sinking, a little under its place.
/// Whole pixels, so the names stay sharp on the way. Rows further down
/// are drawn over those above, which so come out from behind them.
fn place_rows(column: &gtk::Widget, width: i32, height: i32, motion: Motion) {
    let mut place = HEADROOM;
    for row in &layout::visible_children(column) {
        let row_height = row.measure(gtk::Orientation::Vertical, width).1;
        let y = match motion {
            Motion::Rising(time) => rising_y(f64::from(place), f64::from(height), time),
            Motion::Sinking(left) => f64::from(place) + SINK * (1.0 - left),
        };
        let transform = gsk::Transform::new().translate(&graphene::Point::new(0.0, y.round().max(0.0) as f32));
        row.allocate(width, row_height, -1, Some(transform));
        place += row_height;
    }
}

/// The stack as solid as `motion` has it: it fades in over the first part
/// of its opening and out while it sinks. The column as one piece, not row
/// by row: rows lying over each other must not show through.
fn fade(column: &gtk::Box, motion: Motion) {
    let solid = match motion {
        Motion::Rising(time) => time / SOLID_AFTER,
        Motion::Sinking(left) => left,
    };
    column.set_opacity(solid.clamp(0.0, 1.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(name: &str, newest: Option<i64>) -> Candidate<String> {
        Candidate { name: name.into(), hidden: false, newest, item: name.into() }
    }

    #[test]
    fn newest_time_picks_the_latest_known_time() {
        assert_eq!(newest_time(Some(10), Some(30), Some(20)), Some(30));
        assert_eq!(newest_time(None, Some(5), None), Some(5));
        assert_eq!(newest_time(Some(0), None, Some(7)), Some(7));
        assert_eq!(newest_time(Some(-3), Some(2), Some(0)), Some(2));
        assert_eq!(newest_time(None, None, None), None);
        assert_eq!(newest_time(Some(0), Some(0), None), None);
    }

    #[test]
    fn unfinished_downloads_are_told_by_their_ending() {
        assert!(unfinished("film.mkv.part"));
        assert!(unfinished("setup.exe.CRDOWNLOAD"));
        assert!(unfinished("a.crdownload"));
        assert!(!unfinished("partner.txt"));
        assert!(!unfinished("a.part.pdf"));
        assert!(!unfinished("report.pdf"));
    }

    #[test]
    fn latest_puts_the_newest_last() {
        let files = vec![candidate("b", Some(20)), candidate("c", Some(30)), candidate("a", Some(10))];
        assert_eq!(latest(files, 10), ["a", "b", "c"]);
    }

    #[test]
    fn latest_leaves_out_hidden_files_and_unfinished_downloads() {
        let mut hidden = candidate(".secret", Some(50));
        hidden.hidden = true;
        let files = vec![candidate("a", Some(10)), hidden, candidate("film.mkv.part", Some(60))];
        assert_eq!(latest(files, 10), ["a"]);
    }

    #[test]
    fn latest_with_fewer_files_than_asked_shows_them_all() {
        assert_eq!(latest(vec![candidate("a", Some(1)), candidate("b", Some(2))], 10), ["a", "b"]);
        assert!(latest(Vec::<Candidate<String>>::new(), 10).is_empty());
    }

    #[test]
    fn latest_cuts_off_the_oldest() {
        let files = (1..=12).map(|i| candidate(&format!("f{i:02}"), Some(i))).collect();
        let shown = latest(files, 10);
        assert_eq!(shown.len(), 10);
        assert_eq!(shown.first().map(String::as_str), Some("f03"));
        assert_eq!(shown.last().map(String::as_str), Some("f12"));
    }

    #[test]
    fn files_without_a_time_count_as_the_oldest() {
        let files = vec![candidate("dated", Some(1)), candidate("undated", None)];
        assert_eq!(latest(files, 10), ["undated", "dated"]);
        let files = vec![candidate("dated", Some(1)), candidate("undated", None)];
        assert_eq!(latest(files, 1), ["dated"]);
    }

    #[test]
    fn equal_times_are_ordered_by_name() {
        let files = vec![candidate("c", Some(5)), candidate("a", Some(5)), candidate("b", Some(5))];
        assert_eq!(latest(files, 10), ["a", "b", "c"]);
        let files = vec![candidate("b", Some(5)), candidate("c", Some(5)), candidate("a", Some(5))];
        assert_eq!(latest(files, 2), ["b", "c"]);
    }

    #[test]
    fn the_default_folder_is_no_setting() {
        assert!(folder_for(None).equal(&default_folder()));
        assert!(folder_for(Some("")).equal(&default_folder()));
        assert_eq!(setting_for(&default_folder()), None);
        assert_eq!(setting_for(&folder_for(None)), None);
    }

    #[test]
    fn another_folder_is_kept_as_its_uri() {
        let uri = "file:///srv/My%20Files";
        let folder = folder_for(Some(uri));
        assert_eq!(folder.path().as_deref(), Some(std::path::Path::new("/srv/My Files")));
        assert_eq!(setting_for(&folder).as_deref(), Some(uri));
        assert!(folder_for(setting_for(&folder).as_deref()).equal(&folder));
    }

    #[test]
    fn the_home_folder_is_shown_as_a_tilde() {
        assert_eq!(with_tilde("/home/a/Downloads", "/home/a"), "~/Downloads");
        assert_eq!(with_tilde("/home/a", "/home/a"), "~");
        assert_eq!(with_tilde("/home/ab/Downloads", "/home/a"), "/home/ab/Downloads");
        assert_eq!(with_tilde("/srv/files", "/home/a"), "/srv/files");
        assert_eq!(with_tilde("smb://nas/films", "/home/a"), "smb://nas/films");
        assert_eq!(with_tilde("/srv/files", ""), "/srv/files");
    }

    #[test]
    fn the_rows_unfold_together_and_never_pass_one_another() {
        let bottom = 400.0;
        let places = [12.0, 48.0, 84.0, 364.0];
        for place in places {
            assert!((rising_y(place, bottom, 0.0) - bottom).abs() < 1e-9, "starts in the entry");
            assert!((rising_y(place, bottom, 1.0) - place).abs() < 1e-9, "ends in its place");
        }
        for step in 0..=100 {
            let time = f64::from(step) / 100.0;
            for pair in places.windows(2) {
                let (above, below) = (rising_y(pair[0], bottom, time), rising_y(pair[1], bottom, time));
                assert!(above <= below, "the row above is never under the one below ({time})");
                // Nor do they come apart: no gap opens between two rows.
                assert!(below - above <= pair[1] - pair[0] + 1e-9, "no gap at {time}");
            }
        }
    }

    #[test]
    fn the_stack_swings_a_little_past_its_place_and_settles() {
        assert!(risen(0.0).abs() < 1e-9);
        assert!((risen(1.0) - 1.0).abs() < 1e-9);
        let highest = (0..=100).map(|step| risen(f64::from(step) / 100.0)).fold(0.0, f64::max);
        assert!(highest > 1.01 && highest < 1.04, "swings {highest}");
        // The swing fits the room kept for it above the top row, however
        // many rows there are.
        let top = f64::from(HEADROOM);
        let lowest = (0..=100).map(|step| rising_y(top, 500.0, f64::from(step) / 100.0)).fold(f64::MAX, f64::min);
        assert!(lowest < top - 2.0 && lowest >= 0.0, "the top row gets to {lowest}");
    }
}
