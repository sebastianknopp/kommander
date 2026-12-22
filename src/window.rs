// The main window: header bar, toast overlay, the favourites sidebar, the
// two panels and the function-key bar, plus the app menu's actions.
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::clipboard::{self, Clipboard, PastePlan};
use crate::jobs::{self, JobId, Jobs};
use crate::listings::Listings;
use crate::ops::archive::{self, Kind as ArchiveKind};
use crate::ops::transfer::{Answer, Conflict, Kind, Request, Resolution, Summary};
use crate::menu::{self, Command};
use crate::panel::{self, MenuTarget, Panel, entry_file};
use crate::progress::Operations;
use crate::settings::{IconSize, Look, Settings, WindowSize};
use crate::preview::{self, Preview};
use crate::sidebar::Sidebar;
use crate::split::Split;
use crate::stack::{self, Stack};
use crate::start::{self, Target};
use crate::dialogs::label;
use crate::report::{self, Problem};
use crate::{dialogs, editor, fkeybar, network, openwith, ops, preferences, theme};

/// Window-wide state: the two panels, which of them is active, and the settings.
struct State {
    panels: [Rc<Panel>; 2],
    /// Recently visited folders, shared by both panels.
    listings: Rc<Listings>,
    active: Cell<usize>,
    panels_box: gtk::Box,
    /// The two halves of the window. Each holds its panel and, to show in
    /// its place, a preview of the file under the other panel's cursor.
    slots: [gtk::Stack; 2],
    /// The draggable divider between the two slots.
    split: Rc<Split>,
    previews: [Rc<Preview>; 2],
    /// The half the preview covers at the moment, if it is open. In
    /// single-panel mode in a narrow window that is the active panel's own
    /// (the preview takes the list's place, see `preview_in_place`).
    previewing: Cell<Option<usize>>,
    /// Only the active panel is shown (Ctrl+1); the other one keeps its
    /// folder, marks and cursor out of sight, and Tab shows it instead.
    single: Cell<bool>,
    toasts: adw::ToastOverlay,
    /// The favourites sidebar on the left (F1).
    sidebar: Rc<Sidebar>,
    /// The quick folder's latest files (F9, or its entry at the bottom of
    /// the favourites; stack.rs).
    stack: Rc<Stack>,
    settings: RefCell<Settings>,
    /// Copy and move: the worker queue, the header bar button listing the
    /// operations (with the progress strip above the function keys), and
    /// what each operation needs to know when it ends.
    jobs: Jobs,
    operations: Operations,
    transfers: RefCell<HashMap<JobId, Transfer>>,
    /// The archives being made or unpacked (Compress…, Extract Here).
    archives: RefCell<HashMap<JobId, ArchiveJob>>,
    /// The name clash question on screen, if any.
    conflict: RefCell<Option<PendingConflict>>,
    /// The window closes as soon as the cancelled operations have stopped.
    quitting: Cell<bool>,
    /// The question whether to stop and quit is on screen.
    asking_quit: Cell<bool>,
    /// Cut, copy and paste of files (Ctrl+X, Ctrl+C, Ctrl+V).
    clipboard: Rc<Clipboard>,
    /// The top bar and what moves out of it in the Omarchy look (see
    /// `apply_look`): the header bar, the main menu button, and the slot
    /// at the right end of the function-key bar.
    toolbar_view: adw::ToolbarView,
    /// Tells when apps are installed or removed (`watch_new_file_types`).
    apps: gio::AppInfoMonitor,
    header: adw::HeaderBar,
    menu_button: gtk::MenuButton,
    fkey_slot: gtk::Box,
    /// The function-key bar, whose keys the Commander look shows as bare
    /// numbers.
    fkeybar: gtk::Widget,
}

impl State {
    /// F4: the file under `panel`'s cursor in the text editor, as set up
    /// in Preferences (editor.rs).
    fn edit(&self, panel: &Panel) {
        let (command, floats) = {
            let settings = self.settings.borrow();
            (settings.editor_command.clone(), settings.editor_floats)
        };
        panel.edit(&command, floats);
    }

    /// Makes panel `index` the active one. With `focus`, also moves the
    /// keyboard focus into it (not needed when it already got focus by a click).
    fn activate(&self, index: usize, focus: bool) {
        // The preview is in the way of the panel that gets the cursor. With
        // one panel shown, the other one takes the whole place, preview or not.
        if self.previewing.get() == Some(index) || (self.single.get() && self.previewing.get().is_some()) {
            self.close_preview();
        }
        self.active.set(index);
        for (i, panel) in self.panels.iter().enumerate() {
            panel.set_active(i == index);
        }
        // Shown before the focus moves there (never into a hidden panel).
        self.show_slots();
        self.sidebar.set_current(self.panels[index].folder());
        if focus {
            self.panels[index].focus();
        }
    }

    /// The Omarchy look has no top bar, as Omarchy's own apps: the bar is
    /// hidden and the main menu and operations buttons move to the right
    /// end of the function-key bar. The other looks put them back. The
    /// same widgets move (not rebuilt), so their popovers, F10 and the
    /// progress strip keep working. Called at start-up and whenever the
    /// shown look changes (theme.rs). The Commander look is the Omarchy
    /// look in this, and also has its own touches: bare numbers on the
    /// F-keys, titles centred in the frames, the Size column's "►DIR◄".
    fn apply_look(&self, look: Look) {
        let commander = look == Look::Commander;
        fkeybar::show_bare_numbers(&self.fkeybar, commander);
        for panel in &self.panels {
            panel.set_look(look);
        }
        for preview in &self.previews {
            preview.set_title_centred(commander);
        }
        self.sidebar.set_title_centred(commander);

        let menu: &gtk::Widget = self.menu_button.upcast_ref();
        let operations = self.operations.widget();
        let in_slot = menu.parent().as_ref() == Some(self.fkey_slot.upcast_ref());
        let omarchy = matches!(look, Look::Omarchy | Look::Commander);
        if omarchy && !in_slot {
            self.header.remove(menu);
            self.header.remove(operations);
            self.fkey_slot.append(operations);
            self.fkey_slot.append(menu);
        } else if !omarchy && in_slot {
            self.fkey_slot.remove(menu);
            self.fkey_slot.remove(operations);
            // pack_end fills from the right: the menu outermost.
            self.header.pack_end(menu);
            self.header.pack_end(operations);
        }
        self.fkey_slot.set_visible(omarchy);
        self.toolbar_view.set_reveal_top_bars(!omarchy);
    }

    /// Shows both panels with `size` icons (styling lives in style.css).
    fn apply_icon_size(&self, size: IconSize) {
        if size == IconSize::Small {
            self.panels_box.add_css_class("small-icons");
        } else {
            self.panels_box.remove_css_class("small-icons");
        }
    }

    /// The file under the active panel's cursor (None on "..").
    fn cursor_file(&self) -> Option<gio::File> {
        self.panels[self.active.get()].cursor_entry().as_ref().and_then(entry_file)
    }

    /// F3: shows the file under the cursor in place of the opposite panel,
    /// or puts the panel back. With the "Window" setting, GNOME's previewer
    /// window opens (or closes) instead. In single-panel mode the hidden
    /// half comes out for the preview if the window is wide enough for two
    /// panels; otherwise the preview takes the list's place until closed.
    fn toggle_preview(&self) {
        if self.settings.borrow().preview_in_window {
            if let Some(file) = self.cursor_file() {
                preview::show_in_window(&file.uri(), true);
            }
        } else if self.previewing.get().is_some() {
            self.close_preview();
        } else {
            self.show_in_preview(self.cursor_file());
        }
    }

    /// Shows `file` in the preview pane, opening the pane if it is closed.
    fn show_in_preview(&self, file: Option<gio::File>) {
        let covered = self.previewing.get().unwrap_or_else(|| {
            let active = self.active.get();
            let covered = if self.single.get() && !self.split.fits_two() { active } else { 1 - active };
            self.slots[covered].set_visible_child_name("preview");
            self.previewing.set(Some(covered));
            self.show_slots();
            covered
        });
        self.previews[covered].show(file);
    }

    /// F3 on a file picked in the quick folder's stack: shown where F3
    /// shows the file under the cursor (and replaced by that one as soon
    /// as the cursor moves).
    fn preview_file(&self, file: &gio::File) {
        if self.settings.borrow().preview_in_window {
            preview::show_in_window(&file.uri(), false);
        } else {
            self.show_in_preview(Some(file.clone()));
        }
    }

    /// F4 on a file picked in the quick folder's stack.
    fn edit_file(&self, info: &gio::FileInfo, file: &gio::File) {
        if info.file_type() == gio::FileType::Directory {
            return self.toast(dialogs::FOLDERS_NOT_EDITED);
        }
        let (command, floats) = {
            let settings = self.settings.borrow();
            (settings.editor_command.clone(), settings.editor_floats)
        };
        editor::open(&self.toasts, &info.display_name(), file, &command, floats);
    }

    /// Show in Folder: the active panel goes to the folder `file` is in,
    /// with the cursor on it.
    fn reveal(&self, file: &gio::File) {
        let Some(folder) = file.parent() else {
            return;
        };
        if self.preview_in_place() {
            self.close_preview();
        }
        self.panels[self.active.get()].go_to_file(&folder, file.basename().unwrap_or_default());
        self.focus_panel();
    }

    /// Puts the covered panel back, exactly as it was.
    fn close_preview(&self) {
        let Some(covered) = self.previewing.take() else {
            return;
        };
        self.previews[covered].stop();
        self.slots[covered].set_visible_child_name("files");
        self.show_slots();
        // The preview was in the list's place: the list gets the keys back.
        if covered == self.active.get() {
            self.focus_panel();
        }
    }

    /// The preview has taken the active panel's place (single-panel mode,
    /// narrow window): its list is out of sight and has no focus.
    fn preview_in_place(&self) -> bool {
        self.previewing.get() == Some(self.active.get())
    }

    /// Shows both halves, or in single-panel mode only the active panel's
    /// (and the other one while it shows the preview beside it).
    fn show_slots(&self) {
        let (single, active) = (self.single.get(), self.active.get());
        for (i, slot) in self.slots.iter().enumerate() {
            slot.set_visible(!single || i == active || self.previewing.get() == Some(i));
        }
    }

    /// Ctrl+1 (`on`) and Ctrl+2: shows only the active panel, or both.
    fn set_single(&self, on: bool) {
        if self.single.get() == on {
            return;
        }
        self.close_preview();
        self.single.set(on);
        self.show_slots();
        if !self.sidebar.has_focus() {
            self.focus_panel();
        }
        self.settings.borrow_mut().single_panel = on;
        self.save_settings();
    }

    /// The cursor of panel `index` moved: the preview follows.
    fn cursor_moved(&self, index: usize) {
        if index != self.active.get() {
            return;
        }
        if let Some(covered) = self.previewing.get() {
            self.previews[covered].show(self.cursor_file());
        } else if self.settings.borrow().preview_in_window
            && let Some(file) = self.cursor_file()
        {
            preview::follow_in_window(&file.uri());
        }
    }

    /// Sends the active panel to `folder` and gives it the keys (a
    /// favourite, or a folder picked in the quick folder's stack).
    fn go_to(&self, folder: &gio::File) {
        // The list comes back from behind the preview to show the folder.
        if self.preview_in_place() {
            self.close_preview();
        }
        // Already there: the cursor and marks stay as they are.
        self.panels[self.active.get()].go_to(folder);
        self.focus_panel();
    }

    /// F9, or the entry at the bottom of the favourites: shows the quick
    /// folder's latest files (stack.rs), or closes them. They rise from
    /// that entry; with the favourites hidden, from the lower left corner
    /// of the panels.
    fn toggle_stack(&self) {
        if self.stack.is_open() {
            return self.stack.close();
        }
        // The keys go back to the list afterwards: it has to be there.
        if self.preview_in_place() {
            self.close_preview();
        }
        let folder = stack::folder_for(self.settings.borrow().quick_folder.as_deref());
        // Hung on the panels' area, not on the entry itself: with the keys
        // in a child of the sidebar, the sidebar would look as if it had
        // them (its title, the cursor on a favourite).
        let entry = self.sidebar.quick_anchor().and_then(|entry| entry.compute_bounds(&self.toasts));
        let from = match entry {
            Some(entry) => gdk::Rectangle::new(
                entry.x() as i32,
                entry.y() as i32,
                entry.width() as i32,
                entry.height() as i32,
            ),
            None => gdk::Rectangle::new(6, self.toasts.height() - 1, 1, 1),
        };
        self.stack.open(&self.toasts, from, &folder);
    }

    /// Back from the sidebar to the active panel (unless a dialog has the keys).
    /// While the preview stands in the list's place, the focus goes nowhere
    /// (the window's key handler steers the hidden list).
    fn focus_panel(&self) {
        let Some(window) = self.panels_box.root().and_downcast::<adw::ApplicationWindow>() else {
            return;
        };
        if window.visible_dialog().is_some() {
            return;
        }
        if self.preview_in_place() {
            GtkWindowExt::set_focus(&window, None::<&gtk::Widget>);
        } else {
            self.panels[self.active.get()].focus();
        }
    }

    /// A path is being typed in the active panel (Ctrl+L). The keys of
    /// the window's accelerators (Ctrl+H, Ctrl+D, F4, Shift+F4) reach
    /// their actions before the key handler sees them, so those actions
    /// check this themselves.
    fn typing_path(&self) -> bool {
        self.panels[self.active.get()].is_typing_path()
    }

    /// Notes the window's size for the next start: the size it has when not
    /// maximised (GTK keeps that as the default size, also while
    /// maximised), so that un-maximising after a restart gives it back.
    /// Left as it was while the window is fullscreen. (On a tiling desktop
    /// such as Hyprland the compositor decides the size anyway.)
    fn remember_size(&self, window: &adw::ApplicationWindow) {
        if window.is_fullscreen() {
            return;
        }
        let (width, height) = window.default_size();
        self.settings.borrow_mut().window = WindowSize::checked(width, height, window.is_maximized());
    }

    /// Saves the settings, together with each panel's folder and sort order.
    fn save_settings(&self) {
        let mut settings = self.settings.borrow_mut();
        for (i, panel) in self.panels.iter().enumerate() {
            settings.folders[i] = panel.folder().map(|folder| folder.uri().into());
            settings.sort[i] = panel.sort();
        }
        settings.active_panel = self.active.get();
        settings.save();
    }
}

/// The remembered folder `uri` if it still exists and can be reached,
/// otherwise the home folder.
fn start_folder(uri: Option<&str>) -> gio::File {
    uri.map(gio::File::for_uri)
        .filter(|folder| {
            folder.query_file_type(gio::FileQueryInfoFlags::NONE, gio::Cancellable::NONE)
                == gio::FileType::Directory
        })
        .unwrap_or_else(|| gio::File::for_path(glib::home_dir()))
}

/// Folders or files from the command line or another app ("Open With").
/// Without a window yet, it opens with them (see `build`). Otherwise the
/// window comes to the front and the first of them goes to its active panel.
pub fn open(app: &adw::Application, files: &[gio::File]) {
    let window = app.windows().into_iter().find_map(|window| window.downcast::<adw::ApplicationWindow>().ok());
    let Some(window) = window else {
        return build(app, files);
    };
    window.present();
    if let Some(file) = files.first() {
        ActionGroupExt::activate_action(&window, "open-argument", Some(&file.uri().to_variant()));
    }
}

/// The action behind `open` for a window that is already open. The file is
/// looked up without blocking; one that is not there only gets a toast.
fn add_open_action(window: &adw::ApplicationWindow, state: &Rc<State>) {
    let state_weak = Rc::downgrade(state);
    let open_argument = gio::ActionEntry::builder("open-argument")
        .parameter_type(Some(glib::VariantTy::STRING))
        .activate(move |_, _, parameter| {
            let Some(uri) = parameter.and_then(|parameter| parameter.get::<String>()) else {
                return;
            };
            let file = gio::File::for_uri(&uri);
            let state_weak = state_weak.clone();
            glib::spawn_future_local(async move {
                let result = start::resolve_async(&file).await;
                let Some(state) = state_weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(target) => {
                        if let Some(index) = start::panel_for(0, Some(state.active.get())) {
                            state.go_to_target(index, &target);
                        }
                    }
                    Err(error) => state.report(not_opened(&file, &error)),
                }
            });
        })
        .build();
    window.add_action_entries([open_argument]);
}

/// The problem report for an argument that cannot be opened.
fn not_opened(file: &gio::File, error: &glib::Error) -> Problem {
    let summary =
        dialogs::failed(&[start::display_name(file)], "open", "opened", &dialogs::reason(error));
    Problem::new(&summary, dialogs::attempt::OPEN_ARGUMENT)
        .file(label::FILE, file)
        .error(error)
}

impl State {
    /// Panel `index` goes to `target`'s folder, cursor on its file if any.
    fn go_to_target(&self, index: usize, target: &Target) {
        self.panels[index].go_to_target(target);
    }

    /// Changes the recently used server addresses with `change` and saves
    /// them right away.
    fn change_recent_servers(&self, change: impl FnOnce(&[String]) -> Vec<String>) {
        let mut settings = self.settings.borrow_mut();
        settings.recent_servers = change(&settings.recent_servers);
        settings.save();
    }
}

/// Builds the window. `files` are the folders (or files) given on the
/// command line: the first opens in the left panel, the second in the
/// right; a panel without one starts in its remembered folder. Like any
/// other folder, they are what is remembered when the window closes.
pub fn build(app: &adw::Application, files: &[gio::File]) {
    let settings = Settings::load();
    let mut targets: [Option<Target>; 2] = [None, None];
    let mut not_found = Vec::new();
    for (index, file) in files.iter().enumerate() {
        let Some(i) = start::panel_for(index, None) else {
            break;
        };
        match start::resolve(file) {
            Ok(target) => targets[i] = Some(target),
            Err(error) => not_found.push(not_opened(file, &error)),
        }
    }
    // Recently visited folders, remembered for both panels.
    let listings = Rc::new(Listings::default());
    let panels = [0, 1].map(|i| {
        Panel::new(
            &targets[i].as_ref().map_or_else(
                || start_folder(settings.folders[i].as_deref()),
                |target| target.folder().clone(),
            ),
            settings.show_hidden,
            settings.sort[i],
            listings.clone(),
        )
    });

    // The two panels with the draggable line between them (split.rs).
    let panels_box = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .css_classes(["panels", "view"])
        .build();

    let previews = [Preview::new(), Preview::new()];
    let slots = [0, 1].map(|i: usize| {
        let slot = gtk::Stack::builder().css_classes(["slot"]).build();
        slot.add_named(panels[i].widget(), Some("files"));
        slot.add_named(previews[i].widget(), Some("preview"));
        slot
    });
    let split = Split::new(&panels_box, &slots[0], &slots[1], settings.panel_split);

    // The favourites sidebar left of both panels; hidden, it takes no room.
    let sidebar =
        Sidebar::new(settings.show_favourites, &stack::folder_for(settings.quick_folder.as_deref()));
    panels_box.set_hexpand(true);
    let main_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    main_box.append(sidebar.widget());
    main_box.append(&panels_box);

    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&main_box));

    // Header bar like GNOME Files: centred title, primary menu on the right,
    // and left of it the file operations button while copies or moves run
    // (both packed once the state exists, see below).
    let menu_button = main_menu_button();
    let header = adw::HeaderBar::builder()
        .title_widget(&adw::WindowTitle::new("Kommander", ""))
        .build();
    let toolbar_view = adw::ToolbarView::builder()
        .top_bar_style(adw::ToolbarStyle::Raised)
        .bottom_bar_style(adw::ToolbarStyle::Raised)
        .content(&toast_overlay)
        .build();
    toolbar_view.add_top_bar(&header);
    let (fkeybar, fkey_slot) = fkeybar::build();

    let state = Rc::new_cyclic(|state_weak: &std::rc::Weak<State>| {
        let on_event = state_weak.clone();
        let on_cancel = state_weak.clone();
        let on_cut = state_weak.clone();
        State {
            panels,
            listings: listings.clone(),
            active: Cell::new(0),
            panels_box: panels_box.clone(),
            slots,
            split,
            previews,
            previewing: Cell::new(None),
            single: Cell::new(settings.single_panel),
            toasts: toast_overlay.clone(),
            sidebar,
            stack: Stack::new(),
            settings: RefCell::new(settings),
            jobs: Jobs::new(move |event| {
                if let Some(state) = on_event.upgrade() {
                    state.on_job_event(event);
                }
            }),
            operations: Operations::new(move |id| {
                if let Some(state) = on_cancel.upgrade() {
                    state.cancel_transfer(id);
                }
            }),
            transfers: RefCell::default(),
            archives: RefCell::default(),
            conflict: RefCell::default(),
            quitting: Cell::new(false),
            asking_quit: Cell::new(false),
            // Files cut here or in GNOME Files look cut in both panels.
            clipboard: Clipboard::new(move |cut| {
                if let Some(state) = on_cut.upgrade() {
                    for panel in &state.panels {
                        panel.set_cut(cut);
                    }
                }
            }),
            toolbar_view: toolbar_view.clone(),
            apps: gio::AppInfoMonitor::get(),
            header: header.clone(),
            menu_button: menu_button.clone(),
            fkey_slot,
            fkeybar: fkeybar.clone(),
        }
    });
    state.apply_icon_size(state.settings.borrow().icon_size);

    // The preview follows the active panel's cursor.
    for (index, panel) in state.panels.iter().enumerate() {
        let state_weak = Rc::downgrade(&state);
        panel.connect_cursor_changed(move || {
            if let Some(state) = state_weak.upgrade() {
                state.cursor_moved(index);
            }
        });
    }

    connect_sidebar(&state);
    connect_stack(&state);

    // A dragged (or reset) divider is remembered.
    let state_weak = Rc::downgrade(&state);
    state.split.connect_changed(move |ratio| {
        if let Some(state) = state_weak.upgrade() {
            state.settings.borrow_mut().panel_split = ratio;
            state.settings.borrow().save();
        }
    });

    header.pack_end(&menu_button);
    header.pack_end(state.operations.widget());
    // While copies or moves run, a slim progress strip directly above the
    // function-key bar.
    toolbar_view.add_bottom_bar(state.operations.strip());
    toolbar_view.add_bottom_bar(&fkeybar);
    state.apply_look(theme::shown_look());
    let state_weak = Rc::downgrade(&state);
    theme::connect_look_shown(move |look| {
        if let Some(state) = state_weak.upgrade() {
            state.apply_look(look);
        }
    });

    // The size it had when last closed (see `remember_size`).
    let size = state.settings.borrow().window;
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Kommander")
        .default_width(size.width)
        .default_height(size.height)
        .maximized(size.maximized)
        .content(&toolbar_view)
        .build();

    // Sorting by another column is remembered right away.
    for panel in &state.panels {
        let state_weak = Rc::downgrade(&state);
        panel.connect_sort_changed(move || {
            if let Some(state) = state_weak.upgrade() {
                state.save_settings();
            }
        });
    }

    // Shares tell nobody what others change there (gvfs's smb backend
    // watches no folders; GNOME Files misses it too), so share folders on
    // screen are looked at again: every half minute while the window is
    // in front, and when it comes back to the front. Sparingly, by the
    // owner's wish: never in the background, slow folders less often, and
    // the list is touched only if something changed (`Panel::check_share`).
    let state_weak = Rc::downgrade(&state);
    let window_weak = window.downgrade();
    glib::timeout_add_local(SHARE_CHECK_EVERY, move || {
        let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade()) else {
            return glib::ControlFlow::Break;
        };
        if window.is_active() {
            // A little slack: a folder read just after the last tick is
            // a hair short of the full age at this one.
            state.check_shares(SHARE_CHECK_EVERY - Duration::from_secs(5));
        }
        glib::ControlFlow::Continue
    });
    watch_new_file_types(&state);
    let state_weak = Rc::downgrade(&state);
    window.connect_is_active_notify(move |window| {
        if window.is_active()
            && let Some(state) = state_weak.upgrade()
        {
            state.check_shares(SHARE_CHECK_ON_RETURN);
        }
    });

    // Both panels' folders are remembered when the window closes. While
    // copies or moves are running, it first asks whether to stop them.
    let state_weak = Rc::downgrade(&state);
    window.connect_close_request(move |window| {
        let Some(state) = state_weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let running = state.running();
        if running > 0 {
            if !state.quitting.get() && !state.asking_quit.get() {
                state.ask_quit(running);
            }
            return glib::Propagation::Stop;
        }
        state.remember_size(window);
        state.save_settings();
        glib::Propagation::Proceed
    });

    // Back to the panel when the operations list closes. Not right away:
    // the button takes the focus back first (and may be hidden by then,
    // which would leave the focus nowhere).
    let state_weak = Rc::downgrade(&state);
    state.operations.connect_closed(move || {
        let state_weak = state_weak.clone();
        glib::idle_add_local_once(move || {
            // A dialog that opened meanwhile keeps the focus.
            if let Some(state) = state_weak.upgrade() {
                state.focus_panel();
            }
        });
    });

    // Files dropped onto a panel go through the same question as F5 and
    // F6. The active panel stays as it was (as in Nautilus, a drop does
    // not move the focus); the drag started with a click into its panel.
    for panel in &state.panels {
        let state_weak = Rc::downgrade(&state);
        panel.connect_files_dropped(move |sources, dest_dir, kind| {
            if let Some(state) = state_weak.upgrade() {
                files_dropped(&state, sources, dest_dir, kind);
            }
        });
    }

    // Clicking into a panel makes it the active one.
    for (index, panel) in state.panels.iter().enumerate() {
        let state_weak = Rc::downgrade(&state);
        panel.connect_pressed(move || {
            if let Some(state) = state_weak.upgrade()
                && state.active.get() != index
            {
                state.activate(index, true);
            }
        });
    }

    // Double-clicking a panel's path strip copies its folder's path (the
    // click has made the panel the active one already).
    for (index, panel) in state.panels.iter().enumerate() {
        let state_weak = Rc::downgrade(&state);
        panel.connect_path_double_clicked(move || {
            if let Some(state) = state_weak.upgrade() {
                let panel = &state.panels[index];
                copy_paths(&state, panel, panel.path_folder().into_iter().collect());
            }
        });
    }

    // Right-clicking a panel opens its menu (and makes it the active one).
    for (index, panel) in state.panels.iter().enumerate() {
        let state_weak = Rc::downgrade(&state);
        panel.connect_context_menu(move |target| {
            if let Some(state) = state_weak.upgrade() {
                show_menu(&state, index, target);
            }
        });
    }

    // Global keys, caught before any widget sees them: Tab switches panels
    // (so GTK never walks the focus through the widgets), Backspace goes up
    // in the active panel, and typing a character starts type-to-search.
    // While the search field is open it gets the keys instead, except for
    // the few that steer the search. This handler, owned by the window,
    // keeps the window state and with it the panels alive.
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let window_state = state.clone();
    let window_weak = window.downgrade();
    let hold = Rc::new(RefCell::new(crate::hold::Hold::default()));
    let pressed_hold = hold.clone();
    keys.connect_key_pressed(move |controller, key, keycode, modifiers| {
        // Dialogs live inside the window; leave their keys alone. So do
        // popovers (menus, the operations list): their keys pass through
        // here too, but come from a surface of their own.
        let Some(window) = window_weak.upgrade() else {
            return glib::Propagation::Proceed;
        };
        if window.visible_dialog().is_some() {
            return glib::Propagation::Proceed;
        }
        if controller.current_event().and_then(|event| event.surface()) != window.surface() {
            return glib::Propagation::Proceed;
        }
        let active = window_state.active.get();
        let panel = &window_state.panels[active];

        // While a path is being typed (Ctrl+L), the field has the keys:
        // none of the panel's keys below may act, and Ctrl+C/X/V/A edit
        // the text.
        if panel.is_typing_path() {
            return panel.location_key(key, modifiers);
        }
        // A held Up or Down moves at Kommander's own pace (see hold.rs) in
        // whatever list has the keys: the file list, the favourites, the
        // search's matches, the preview standing in the list's place.
        // Dialogs, menus and the path field never get here, so text keeps
        // the system's repeat.
        if matches!(key, gdk::Key::Up | gdk::Key::KP_Up | gdk::Key::Down | gdk::Key::KP_Down)
            && !pressed_hold.borrow_mut().press(keycode, Instant::now())
        {
            return glib::Propagation::Stop;
        }
        // Ctrl+L: type a path, as in GNOME Files (also from the sidebar).
        if modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::CONTROL_MASK
            && key.to_lower() == gdk::Key::l
        {
            panel.close_search();
            // The path strip is part of the list the preview stands in for.
            if window_state.preview_in_place() {
                window_state.close_preview();
            }
            panel.edit_location();
            return glib::Propagation::Stop;
        }

        // Ctrl+Space pauses or resumes the video or sound in the preview.
        if !panel.is_searching()
            && modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::CONTROL_MASK
            && matches!(key, gdk::Key::space | gdk::Key::KP_Space)
            && let Some(covered) = window_state.previewing.get()
            && window_state.previews[covered].toggle_playing()
        {
            return glib::Propagation::Stop;
        }

        // Ctrl+J opens the list of running copies and moves (as browsers
        // open their downloads).
        if !panel.is_searching()
            && modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::CONTROL_MASK
            && key.to_lower() == gdk::Key::j
            && window_state.operations.popup()
        {
            return glib::Propagation::Stop;
        }

        // F1 shows or hides the favourites sidebar, from anywhere (the
        // search field closes). Not an accelerator, so that it can't fire
        // while a dialog is open.
        if key == gdk::Key::F1 && !modifiers.intersects(any_modifier()) {
            panel.close_search();
            let _ = WidgetExt::activate_action(&window, "win.favourites", None);
            return glib::Propagation::Stop;
        }

        // F9 shows the quick folder's latest files (stack.rs), from
        // anywhere, as F1. In the stack itself F9 closes it again (its
        // keys are its own, see above).
        if key == gdk::Key::F9 && !modifiers.intersects(any_modifier()) {
            panel.close_search();
            window_state.toggle_stack();
            return glib::Propagation::Stop;
        }

        // Ctrl+1 shows only the active panel, Ctrl+2 both (from anywhere,
        // as F1). Caught here so that they work whatever has the focus.
        if modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::CONTROL_MASK
            && matches!(key, gdk::Key::_1 | gdk::Key::KP_1 | gdk::Key::_2 | gdk::Key::KP_2)
        {
            panel.close_search();
            let one = matches!(key, gdk::Key::_1 | gdk::Key::KP_1);
            window.change_action_state("single-panel", &one.to_variant());
            return glib::Propagation::Stop;
        }

        // While the keyboard is in the sidebar, its keys are its own: none
        // of the panel's keys below may act on the panel's files from there.
        if window_state.sidebar.has_focus() {
            return sidebar_key(&window_state, key, modifiers);
        }

        // While the panel's share can't be reached, its list is greyed:
        // only Try Again and the keys that go somewhere else get through.
        if panel.is_unreachable() {
            return unreachable_key(&window_state, key, modifiers);
        }

        // While the panel waits for a slow folder, its files are out of
        // sight: only the keys that go somewhere else get through.
        if panel.is_waiting() {
            return waiting_key(&window_state, key, modifiers);
        }

        // While the preview stands in the list's place, the list is out of
        // sight: only the keys that make sense for the previewed file act.
        if window_state.preview_in_place()
            && let Some(handled) = in_place_preview_key(&window_state, key, modifiers)
        {
            return handled;
        }

        // Ctrl+A marks all files, Ctrl+Shift+A none. (Caught here because
        // the list would otherwise take Ctrl+A as its own "select all".)
        // While searching, Ctrl+A selects the search text instead.
        if !panel.is_searching()
            && modifiers & !gdk::ModifierType::SHIFT_MASK == gdk::ModifierType::CONTROL_MASK
            && key.to_lower() == gdk::Key::a
        {
            panel.mark_all(!modifiers.contains(gdk::ModifierType::SHIFT_MASK));
            return glib::Propagation::Stop;
        }

        // Ctrl+Shift+C copies the paths of the files acted on as text; on
        // ".." (or in an empty folder) the folder's own. While searching,
        // the search field keeps it.
        if !panel.is_searching()
            && modifiers & !gdk::ModifierType::LOCK_MASK
                == gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::SHIFT_MASK
            && key.to_lower() == gdk::Key::c
        {
            let mut files = panel.files_to_act_on();
            if files.is_empty() {
                files.extend(panel.folder());
            }
            copy_paths(&window_state, panel, files);
            return glib::Propagation::Stop;
        }

        // Ctrl+X, Ctrl+C, Ctrl+V: cut, copy and paste files. (While
        // searching, the search field keeps them for its text; dialogs and
        // menus never get here.)
        if !panel.is_searching()
            && modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::CONTROL_MASK
        {
            match key.to_lower() {
                gdk::Key::x => window_state.clipboard.put(&panel.files_to_act_on(), true),
                gdk::Key::c => window_state.clipboard.put(&panel.files_to_act_on(), false),
                gdk::Key::v => {
                    if let Some(folder) = panel.folder() {
                        paste(&window_state, folder);
                    }
                }
                _ => return glib::Propagation::Proceed,
            }
            return glib::Propagation::Stop;
        }

        if modifiers.intersects(
            gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK,
        ) {
            return glib::Propagation::Proceed;
        }
        let is_tab = matches!(key, gdk::Key::Tab | gdk::Key::ISO_Left_Tab | gdk::Key::KP_Tab);

        if panel.is_searching() {
            match key {
                gdk::Key::Up | gdk::Key::KP_Up => panel.search_step(false),
                gdk::Key::Down | gdk::Key::KP_Down => panel.search_step(true),
                gdk::Key::Return | gdk::Key::KP_Enter | gdk::Key::ISO_Enter => {
                    panel.search_activate()
                }
                gdk::Key::Escape => panel.close_search(),
                _ if is_tab => {
                    panel.close_search();
                    window_state.activate(1 - active, true);
                }
                // Everything else (text, Backspace, Left/Right...) edits the search.
                _ => return glib::Propagation::Proceed,
            }
            return glib::Propagation::Stop;
        }

        // Tab goes to the other panel; if the preview covers it, the
        // preview closes first.
        if is_tab {
            window_state.activate(1 - active, true);
            return glib::Propagation::Stop;
        }
        if key == gdk::Key::Escape && window_state.previewing.get().is_some() {
            window_state.close_preview();
            return glib::Propagation::Stop;
        }
        // Left and Right step across the window: favourites, left panel,
        // right panel (the keys do nothing else in a file list).
        match key {
            gdk::Key::Left | gdk::Key::KP_Left if active == 1 => {
                window_state.activate(0, true);
                return glib::Propagation::Stop;
            }
            gdk::Key::Left | gdk::Key::KP_Left => {
                if window_state.settings.borrow().show_favourites {
                    window_state.sidebar.focus_in();
                }
                return glib::Propagation::Stop;
            }
            gdk::Key::Right | gdk::Key::KP_Right => {
                if active == 0 {
                    window_state.activate(1, true);
                }
                return glib::Propagation::Stop;
            }
            _ => {}
        }
        // Up and Down stop at the first and last row, as in Nimble Commander
        // and GNOME Files: GTK's list does that itself (its move binding does
        // nothing at the ends), so nothing is needed here.
        if key == gdk::Key::BackSpace && !modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
            panel.open_parent();
            return glib::Propagation::Stop;
        }
        // The Menu key and Shift+F10 open the right-click menu for the
        // row under the cursor, as everywhere in GTK.
        let shift_only = modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::SHIFT_MASK;
        if key == gdk::Key::Menu || (key == gdk::Key::F10 && shift_only) {
            show_menu(&window_state, active, panel.cursor_menu_target());
            return glib::Propagation::Stop;
        }
        // The file operation keys. Handled here rather than as accelerators,
        // so that they never fire while the search field or a dialog has the
        // keys (where Delete edits text).
        let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
        let operation = match key {
            gdk::Key::F2 if !shift => Some("rename"),
            gdk::Key::F3 if !shift => Some("view"),
            gdk::Key::F5 if !shift => Some("copy"),
            gdk::Key::F6 if !shift => Some("move"),
            gdk::Key::F7 if !shift => Some("mkdir"),
            gdk::Key::F8 | gdk::Key::Delete | gdk::Key::KP_Delete if shift => {
                Some("delete-permanently")
            }
            gdk::Key::F8 | gdk::Key::Delete | gdk::Key::KP_Delete => Some("delete"),
            _ => None,
        };
        if let Some(operation) = operation {
            let _ = WidgetExt::activate_action(&window, &format!("win.{operation}"), None);
            return glib::Propagation::Stop;
        }
        // Space and Insert mark the file under the cursor and move on.
        if matches!(
            key,
            gdk::Key::space | gdk::Key::KP_Space | gdk::Key::Insert | gdk::Key::KP_Insert
        ) {
            panel.toggle_mark_and_advance();
            return glib::Propagation::Stop;
        }
        // A printable character starts the search (Space never gets here).
        if let Some(c) = key.to_unicode()
            && !c.is_control()
            && !c.is_whitespace()
        {
            panel.start_search(c);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    // Always noted, whatever has the keys: a missed release would make the
    // next press look like a repeat.
    keys.connect_key_released(move |_, _, keycode, _| hold.borrow_mut().release(keycode));
    window.add_controller(keys);

    // Nothing may still be playing when the program ends.
    let previews = state.previews.clone();
    app.connect_shutdown(move |_| {
        for preview in &previews {
            preview.stop();
        }
    });

    add_app_actions(app, &window, &state);
    add_window_actions(app, &window, &state);
    add_open_action(&window, &state);

    window.present();
    // The panel active last time, unless folders were given to open (the
    // first of them, in the left panel, is what should be in sight).
    let first = if files.is_empty() { state.settings.borrow().active_panel.min(1) } else { 0 };
    state.activate(first, true);
    // A file given on the command line: the cursor goes onto it.
    for (i, target) in targets.iter().enumerate() {
        if let Some(target) = target
            && target.cursor_on().is_some()
        {
            state.go_to_target(i, target);
        }
    }
    for problem in not_found {
        state.report(problem);
    }
}

/// Ctrl, Alt, Super and Shift.
fn any_modifier() -> gdk::ModifierType {
    gdk::ModifierType::CONTROL_MASK
        | gdk::ModifierType::ALT_MASK
        | gdk::ModifierType::SUPER_MASK
        | gdk::ModifierType::SHIFT_MASK
}

/// A key pressed while the focus is in the favourites sidebar. Up, Down,
/// Home, End and Enter go to the list itself; Escape and Tab go back to the panel,
/// Right steps to the panel beside it; Delete
/// removes a favourite. The panel's own keys are swallowed, so that they
/// can't act on files the user doesn't see the cursor on.
fn sidebar_key(state: &State, key: gdk::Key, modifiers: gdk::ModifierType) -> glib::Propagation {
    use gdk::Key;
    let ctrl_alt = modifiers.intersects(
        gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK,
    );
    let shift = modifiers.contains(gdk::ModifierType::SHIFT_MASK);
    match key {
        Key::Tab | Key::ISO_Left_Tab | Key::KP_Tab | Key::Escape if !ctrl_alt => state.focus_panel(),
        // Right steps to the panel beside the sidebar, the left one (with
        // one panel shown, to that one); Left has nowhere to go.
        Key::Right | Key::KP_Right if !ctrl_alt => {
            if state.single.get() {
                state.focus_panel();
            } else {
                state.activate(0, true);
            }
        }
        Key::Left | Key::KP_Left if !ctrl_alt => {}
        Key::Delete | Key::KP_Delete if !ctrl_alt && !shift => state.sidebar.remove_focused(),
        Key::F2 | Key::F3 | Key::F4 | Key::F5 | Key::F6 | Key::F7 | Key::F8 => {}
        Key::Delete | Key::KP_Delete | Key::Insert | Key::KP_Insert | Key::BackSpace => {}
        // The list would take Space as Enter and hand the keys back to the
        // panel, where the next Space marks a file; only Enter goes places.
        Key::space | Key::KP_Space => {}
        // Ctrl+A would mark all files in the panel.
        _ if ctrl_alt && key.to_lower() == Key::a => {}
        // The list's own keys, and accelerators such as Ctrl+D and Ctrl+H.
        _ => return glib::Propagation::Proceed,
    }
    glib::Propagation::Stop
}

/// A key pressed while the active panel waits for a slow folder (the
/// spinner shows). Escape and Backspace go back to the folder shown before
/// (at start-up, with nothing to go back to, Escape keeps waiting and
/// Backspace goes to the parent folder); Tab goes to the other panel. The
/// keys reaching here that act on files (Enter, F2, F3, F5–F8, Space,
/// Insert, Ctrl+A, Ctrl+X/C/V, type-to-search, the Menu key) and the
/// cursor keys do nothing. Ctrl+L, F1, Ctrl+J and the accelerators (Ctrl+H,
/// Ctrl+comma and the like) are handled before this, or never come here;
/// F4, Shift+F4 and Ctrl+D check for themselves.
fn waiting_key(state: &State, key: gdk::Key, modifiers: gdk::ModifierType) -> glib::Propagation {
    use gdk::Key;
    let panel = &state.panels[state.active.get()];
    let plain = !modifiers.intersects(any_modifier());
    match key {
        Key::Escape if plain => {
            panel.cancel_travel();
        }
        Key::BackSpace if plain => {
            if !panel.cancel_travel() {
                panel.open_parent();
            }
        }
        Key::Tab | Key::ISO_Left_Tab | Key::KP_Tab
            if !modifiers.intersects(any_modifier() & !gdk::ModifierType::SHIFT_MASK) =>
        {
            state.activate(1 - state.active.get(), true)
        }
        // F10 opens the main menu.
        Key::F10 if plain => return glib::Propagation::Proceed,
        _ => {}
    }
    glib::Propagation::Stop
}

/// A key pressed while the active panel's share can't be reached (the
/// page over its greyed list, see `Panel::show_unreachable`). Enter and
/// Ctrl+R try again; Escape and Backspace go back to where the panel was
/// before the share (or home); Tab goes to the other panel; F10 opens the
/// main menu. Everything that would act on the greyed files does nothing,
/// as while waiting (`waiting_key`).
fn unreachable_key(state: &State, key: gdk::Key, modifiers: gdk::ModifierType) -> glib::Propagation {
    use gdk::Key;
    let panel = &state.panels[state.active.get()];
    let plain = !modifiers.intersects(any_modifier());
    let ctrl = modifiers & !gdk::ModifierType::LOCK_MASK == gdk::ModifierType::CONTROL_MASK;
    match key {
        Key::Return | Key::KP_Enter if plain => panel.try_again(),
        _ if ctrl && key.to_lower() == Key::r => panel.try_again(),
        Key::Escape | Key::BackSpace if plain => panel.leave_unreachable(),
        Key::Tab | Key::ISO_Left_Tab | Key::KP_Tab
            if !modifiers.intersects(any_modifier() & !gdk::ModifierType::SHIFT_MASK) =>
        {
            state.activate(1 - state.active.get(), true)
        }
        Key::F10 if plain => return glib::Propagation::Proceed,
        _ => {}
    }
    glib::Propagation::Stop
}

/// A key pressed while the preview stands in the place of the active
/// panel's list (single-panel mode in a narrow window). Escape closes it,
/// Tab goes to the other panel, Up and Down move the hidden list's cursor
/// (the preview follows), Enter opens the file. The file operation keys,
/// Ctrl+X/C/V and Ctrl+Shift+C act on the previewed file as usual (None:
/// on to their code). Keys for what is out of sight (marking, Backspace,
/// type-to-search, the Menu key, Ctrl+A) do nothing.
fn in_place_preview_key(state: &State, key: gdk::Key, modifiers: gdk::ModifierType) -> Option<glib::Propagation> {
    use gdk::Key;
    let active = state.active.get();
    let panel = &state.panels[active];
    let plain = !modifiers.intersects(any_modifier());
    let ctrl = modifiers & !(gdk::ModifierType::LOCK_MASK | gdk::ModifierType::SHIFT_MASK)
        == gdk::ModifierType::CONTROL_MASK;
    match key {
        Key::Escape if plain => state.close_preview(),
        Key::Tab | Key::ISO_Left_Tab | Key::KP_Tab
            if !modifiers.intersects(any_modifier() & !gdk::ModifierType::SHIFT_MASK) =>
        {
            state.activate(1 - active, true)
        }
        Key::Up | Key::KP_Up if plain => panel.step_cursor(false),
        Key::Down | Key::KP_Down if plain => panel.step_cursor(true),
        Key::Return | Key::KP_Enter | Key::ISO_Enter if plain => panel.open_cursor(),
        Key::F2 | Key::F3 | Key::F5 | Key::F6 | Key::F7 | Key::F8 | Key::Delete | Key::KP_Delete => return None,
        Key::F10 if plain => return Some(glib::Propagation::Proceed),
        _ if ctrl && matches!(key.to_lower(), Key::x | Key::c | Key::v) => return None,
        _ => {}
    }
    Some(glib::Propagation::Stop)
}

/// Connects the favourites sidebar: its entries send the active panel
/// there, it follows the active panel's folder, files dropped onto it go
/// the same way as files dropped onto a panel, and panels showing a drive
/// that goes away go home.
fn connect_sidebar(state: &Rc<State>) {
    let state_weak = Rc::downgrade(state);
    state.sidebar.connect_open(move |folder| {
        if let Some(state) = state_weak.upgrade() {
            state.go_to(&folder);
        }
    });

    for (index, panel) in state.panels.iter().enumerate() {
        let state_weak = Rc::downgrade(state);
        panel.connect_folder_changed(move || {
            if let Some(state) = state_weak.upgrade()
                && state.active.get() == index
            {
                state.sidebar.set_current(state.panels[index].folder());
            }
        });
    }

    let state_weak = Rc::downgrade(state);
    state.sidebar.connect_files_dropped(move |sources, dest_dir, kind| {
        if let Some(state) = state_weak.upgrade() {
            files_dropped(&state, sources, dest_dir, kind);
        }
    });

    let state_weak = Rc::downgrade(state);
    state.sidebar.connect_trash_dropped(move |sources| {
        if let Some(state) = state_weak.upgrade() {
            trash_dropped(&state, sources);
        }
    });

    let state_weak = Rc::downgrade(state);
    // A drive unmounted with its eject button: panels in it go home, so
    // they don't keep it busy. A network share that dropped by itself (a
    // VPN switch, sleep): panels stay and connect it again
    // (`Panel::connection_lost`), saying so if they can't.
    state.sidebar.connect_location_gone(move |(root, deliberate)| {
        let Some(state) = state_weak.upgrade() else {
            return;
        };
        let home = gio::File::for_path(glib::home_dir());
        let inside = |folder: Option<gio::File>| {
            folder.is_some_and(|folder| folder.equal(&root) || folder.has_prefix(&root))
        };
        for panel in &state.panels {
            if !deliberate && !root.is_native() {
                if inside(panel.folder()) {
                    panel.connection_lost();
                }
            } else if inside(panel.folder()) || inside(panel.destination()) {
                panel.go_to(&home);
            }
        }
        state.listings.forget_under(&root);
    });
}

/// Connects the quick folder's stack (stack.rs): its entry at the bottom
/// of the favourites opens it (as F9 does); a file picked in it opens with
/// its app, a folder (or the top row) in the active panel; F5 and F6 there
/// copy or move the file into the active panel's folder.
fn connect_stack(state: &Rc<State>) {
    let state_weak = Rc::downgrade(state);
    state.sidebar.connect_quick(move |()| {
        if let Some(state) = state_weak.upgrade() {
            state.toggle_stack();
        }
    });

    // Closed, with or without a file picked: the keys go back to the
    // panel, as after Enter on a favourite.
    let state_weak = Rc::downgrade(state);
    state.stack.connect_closed(move |()| {
        if let Some(state) = state_weak.upgrade() {
            state.focus_panel();
        }
    });

    let state_weak = Rc::downgrade(state);
    state.stack.connect_go_to(move |folder| {
        if let Some(state) = state_weak.upgrade() {
            state.go_to(&folder);
        }
    });

    let state_weak = Rc::downgrade(state);
    state.stack.connect_open(move |(file, info)| {
        if let Some(state) = state_weak.upgrade() {
            panel::open_in_default_app(&state.toasts, &info, &file);
        }
    });

    let state_weak = Rc::downgrade(state);
    state.stack.connect_transfer(move |(file, kind)| {
        if let Some(state) = state_weak.upgrade() {
            stack_transfer(&state, file, kind);
        }
    });

    let state_weak = Rc::downgrade(state);
    state.stack.connect_menu(move |(picked, on, at)| {
        if let Some(state) = state_weak.upgrade() {
            stack_menu(&state, picked, &on, at);
        }
    });

    let state_weak = Rc::downgrade(state);
    state.stack.connect_command(move |(picked, command)| {
        if let Some(state) = state_weak.upgrade() {
            run_stack_command(&state, &picked, command);
        }
    });
}

/// A right-click (or the Menu key) on a file in the quick folder's stack:
/// the panels' menu for it (menu.rs), on the stack. The stack stays up
/// under the menu and goes once an item is chosen.
fn stack_menu(state: &Rc<State>, picked: stack::Picked, on: &gtk::Widget, at: gdk::Rectangle) {
    let kind = match picked.info.file_type() {
        gio::FileType::Directory => menu::On::Folder,
        _ => menu::On::File,
    };
    let context = menu::Context {
        on: kind,
        count: 1,
        can_paste: state.clipboard.has_files(),
        network: false,
        zips: kind == menu::On::File && is_zip(&picked.file),
        stack: true,
    };
    let state_weak = Rc::downgrade(state);
    menu::popup(
        on,
        &context,
        &at,
        move |command| {
            if let Some(state) = state_weak.upgrade() {
                state.stack.run(picked.clone(), command);
            }
        },
        {
            let state_weak = Rc::downgrade(state);
            move || {
                if let Some(state) = state_weak.upgrade() {
                    state.stack.menu_closed();
                }
            }
        },
    );
}

/// Runs the menu's `command` on a file picked in the quick folder's stack
/// (chosen in its menu or by its key), the same way as in a panel: same
/// questions, Undo, operations queue and toasts. If a panel shows the
/// file's folder, its cursor follows as if the file had been picked
/// there; otherwise nothing in the panels moves.
fn run_stack_command(state: &Rc<State>, picked: &stack::Picked, command: Command) {
    let window = state.panels_box.root().and_downcast::<adw::ApplicationWindow>();
    if window.is_some_and(|window| window.visible_dialog().is_some()) {
        return;
    }
    let (file, info) = (picked.file.clone(), &picked.info);
    let is_folder = info.file_type() == gio::FileType::Directory;
    let Some(folder) = file.parent() else {
        return;
    };
    let active = &state.panels[state.active.get()];
    let shown_in = (state.panels.iter())
        .find(|panel| !panel.is_waiting() && panel.folder().is_some_and(|shown| shown.equal(&folder)));
    let names = || HashSet::clone(&picked.names);
    match command {
        Command::Open if is_folder => state.go_to(&file),
        Command::Open => panel::open_in_default_app(&state.toasts, info, &file),
        Command::OpenWith => open_with(state, info, &file),
        Command::Preview => state.preview_file(&file),
        Command::Edit => state.edit_file(info, &file),
        Command::Terminal => active.open_terminal_in(&file),
        Command::Reveal => state.reveal(&file),
        Command::Cut => state.clipboard.put(&[file], true),
        Command::Copy => state.clipboard.put(&[file], false),
        Command::CopyPath => copy_paths(state, active, vec![file]),
        Command::CopyToOther => stack_transfer(state, file, Kind::Copy),
        Command::MoveToOther => stack_transfer(state, file, Kind::Move),
        Command::Rename => {
            let old = info.display_name().to_string();
            rename_file(state, shown_in, file, old, is_folder, names())
        }
        Command::PasteInto => paste(state, file),
        Command::Trash => ask_to_trash(state, shown_in, vec![file]),
        Command::Delete => delete_permanently(state, shown_in, vec![file], false),
        Command::Compress => compress_in(state, shown_in, folder, names(), vec![file], is_folder),
        Command::Extract => extract_in(state, shown_in, folder, vec![file]),
        Command::AddFavourite => state.sidebar.add_folder(&file),
        // Not offered for a file in the stack.
        Command::Paste | Command::NewFolder | Command::NewTextFile => {}
    }
}

/// F5 or F6 in the quick folder's stack: asks, then copies or moves `file`
/// into the active panel's folder ("bring it here"), the same way on as
/// files dropped onto that panel. Refused where F5 and F6 into a panel
/// are, and when the file is in that folder already.
fn stack_transfer(state: &Rc<State>, file: gio::File, kind: Kind) {
    let panel = &state.panels[state.active.get()];
    if let Some(server) = panel.unreachable_server() {
        return state.toast(&dialogs::unreachable_target(&server));
    }
    if panel.is_waiting() {
        if let Some(on_its_way) = panel.destination() {
            state.toast(&dialogs::still_loading(&file_name(&on_its_way)));
        }
        return;
    }
    let Some(dest_dir) = panel.folder() else {
        return;
    };
    if file.parent().is_some_and(|parent| parent.equal(&dest_dir)) {
        return state.toast(&dialogs::already_here(&file_name(&file)));
    }
    files_dropped(state, vec![file], dest_dir, kind);
}

/// The primary menu's button (header bar, or function-key bar in the
/// Omarchy look).
fn main_menu_button() -> gtk::MenuButton {
    let menu = gio::Menu::new();
    let view_section = gio::Menu::new();
    let favourites_item = gio::MenuItem::new(Some("Show _Favourites"), Some("win.favourites"));
    // F1 is caught by the window's key handler, not an accelerator; shown anyway.
    favourites_item.set_attribute_value("accel", Some(&"F1".to_variant()));
    view_section.append_item(&favourites_item);
    let single_item = gio::MenuItem::new(Some(dialogs::SINGLE_PANEL_MENU), Some("win.single-panel"));
    // Ctrl+1 and Ctrl+2 are caught by the window's key handler as well.
    single_item.set_attribute_value("accel", Some(&"<Control>1".to_variant()));
    view_section.append_item(&single_item);
    view_section.append(Some("Show _Hidden Files"), Some("win.show-hidden"));
    view_section.append(Some("_Reload"), Some("win.reload"));
    menu.append_section(None, &view_section);
    let places_section = gio::Menu::new();
    places_section.append(Some(dialogs::CONNECT_TO_SERVER), Some("win.connect-server"));
    menu.append_section(None, &places_section);
    let app_section = gio::Menu::new();
    app_section.append(Some("_Preferences"), Some("app.preferences"));
    app_section.append(Some("_Keyboard Shortcuts"), Some("app.shortcuts"));
    app_section.append(Some("Show _Error Log"), Some("app.error-log"));
    app_section.append(Some("_About Kommander"), Some("app.about"));
    menu.append_section(None, &app_section);
    gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .menu_model(&menu)
        .primary(true)
        .tooltip_text("Main Menu")
        .build()
}

/// The primary menu's actions. They belong to the application (GNOME
/// convention) and act on this window, the only one.
fn add_app_actions(app: &adw::Application, window: &adw::ApplicationWindow, state: &Rc<State>) {
    let window_weak = window.downgrade();
    let state_weak = Rc::downgrade(state);
    let preferences = gio::ActionEntry::builder("preferences")
        .activate(move |_, _, _| {
            let (Some(window), Some(state)) = (window_weak.upgrade(), state_weak.upgrade()) else {
                return;
            };
            let for_icons = Rc::downgrade(&state);
            let for_preview = Rc::downgrade(&state);
            let for_look = Rc::downgrade(&state);
            let for_translucent = Rc::downgrade(&state);
            let for_editor = Rc::downgrade(&state);
            let for_quick_folder = Rc::downgrade(&state);
            preferences::present(
                &window,
                &state.settings.borrow(),
                move |size| {
                    if let Some(state) = for_icons.upgrade() {
                        state.apply_icon_size(size);
                        state.settings.borrow_mut().icon_size = size;
                        state.settings.borrow().save();
                    }
                },
                move |in_window| {
                    if let Some(state) = for_preview.upgrade() {
                        // Whichever preview is open belongs to the old setting.
                        state.close_preview();
                        preview::close_window();
                        state.settings.borrow_mut().preview_in_window = in_window;
                        state.settings.borrow().save();
                    }
                },
                move |look| {
                    // theme.rs then calls back `apply_look` (top bar).
                    theme::set_look(look);
                    if let Some(state) = for_look.upgrade() {
                        state.settings.borrow_mut().look = look;
                        state.settings.borrow().save();
                    }
                },
                move |translucent| {
                    theme::set_translucent(translucent);
                    if let Some(state) = for_translucent.upgrade() {
                        state.settings.borrow_mut().translucent = translucent;
                        state.settings.borrow().save();
                    }
                },
                move |change| {
                    if let Some(state) = for_editor.upgrade() {
                        match change {
                            preferences::EditorChange::Command(command) => state.settings.borrow_mut().editor_command = command,
                            preferences::EditorChange::Floats(floats) => state.settings.borrow_mut().editor_floats = floats,
                        }
                        state.settings.borrow().save();
                    }
                },
                move |quick_folder| {
                    if let Some(state) = for_quick_folder.upgrade() {
                        state.sidebar.set_quick_folder(&stack::folder_for(quick_folder.as_deref()));
                        state.settings.borrow_mut().quick_folder = quick_folder;
                        state.settings.borrow().save();
                    }
                },
            );
        })
        .build();

    let window_weak = window.downgrade();
    let shortcuts = gio::ActionEntry::builder("shortcuts")
        .activate(move |_, _, _| {
            if let Some(window) = window_weak.upgrade() {
                shortcuts_dialog().present(Some(&window));
            }
        })
        .build();

    let window_weak = window.downgrade();
    let about = gio::ActionEntry::builder("about")
        .activate(move |_, _, _| {
            if let Some(window) = window_weak.upgrade() {
                about_dialog().present(Some(&window));
            }
        })
        .build();

    // The error log; its "Show in Panel" takes the active panel to the
    // log's folder, cursor on the log.
    let window_weak = window.downgrade();
    let state_weak = Rc::downgrade(state);
    let error_log = gio::ActionEntry::builder("error-log")
        .activate(move |_, _, _| {
            let Some(window) = window_weak.upgrade() else {
                return;
            };
            let state_weak = state_weak.clone();
            report::present_log(&window, move |log| {
                if let (Some(state), Some(folder), Some(name)) =
                    (state_weak.upgrade(), log.parent(), log.basename())
                {
                    state.panels[state.active.get()].go_to_file(&folder, name);
                    state.focus_panel();
                }
            });
        })
        .build();

    app.add_action_entries([preferences, shortcuts, error_log, about]);
    app.set_accels_for_action("app.preferences", &["<Control>comma"]);
    app.set_accels_for_action("app.shortcuts", &["<Control>question"]);
}

/// Actions that act on the panels, bound to keys and to the function-key bar.
fn add_window_actions(
    app: &adw::Application,
    window: &adw::ApplicationWindow,
    state: &Rc<State>,
) {
    // Ctrl+H: show or hide hidden files in both panels.
    let state_weak = Rc::downgrade(state);
    let show_hidden = gio::ActionEntry::builder("show-hidden")
        .state(state.settings.borrow().show_hidden.to_variant())
        .activate(move |_, action, _| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            if state.typing_path() {
                return;
            }
            let show = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            action.set_state(&show.to_variant());
            for panel in &state.panels {
                panel.set_show_hidden(show);
            }
            state.settings.borrow_mut().show_hidden = show;
            state.save_settings();
        })
        .build();

    // F4: open the file under the cursor in the text editor. (Not from the
    // sidebar, where the panel's cursor is out of sight.)
    let state_weak = Rc::downgrade(state);
    let edit = gio::ActionEntry::builder("edit")
        .activate(move |_, _, _| {
            if let Some(state) = state_weak.upgrade()
                && !state.sidebar.has_focus()
                && !state.typing_path()
                && !state.panels[state.active.get()].is_waiting()
            {
                state.edit(&state.panels[state.active.get()]);
            }
        })
        .build();

    // Shift+F4: open a terminal in the active panel's folder.
    let state_weak = Rc::downgrade(state);
    let terminal = gio::ActionEntry::builder("terminal")
        .activate(move |_, _, _| {
            if let Some(state) = state_weak.upgrade()
                && !state.sidebar.has_focus()
                && !state.typing_path()
                && !state.panels[state.active.get()].is_waiting()
            {
                state.panels[state.active.get()].open_terminal();
            }
        })
        .build();

    // F1 (caught in the key handler) or the menu: show or hide the
    // favourites sidebar. Shown, it takes the focus; hidden, the panel does.
    let state_weak = Rc::downgrade(state);
    let window_weak = window.downgrade();
    let favourites = gio::ActionEntry::builder("favourites")
        .state(state.settings.borrow().show_favourites.to_variant())
        .activate(move |_, action, _| {
            let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade()) else {
                return;
            };
            if window.visible_dialog().is_some() {
                return;
            }
            let show = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            action.set_state(&show.to_variant());
            state.sidebar.set_shown(show);
            if show {
                state.sidebar.focus_in();
            } else {
                state.focus_panel();
            }
            state.settings.borrow_mut().show_favourites = show;
            state.save_settings();
        })
        .build();

    // Ctrl+1 / Ctrl+2 (caught in the key handler) or the menu's check
    // item: one panel or both. The menu toggles; the keys set the state.
    let state_weak = Rc::downgrade(state);
    let window_weak = window.downgrade();
    let single_panel = gio::ActionEntry::builder("single-panel")
        .state(state.settings.borrow().single_panel.to_variant())
        .activate(|_, action, _| {
            let on = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            action.change_state(&on.to_variant());
        })
        .change_state(move |_, action, value| {
            let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade()) else {
                return;
            };
            let Some(on) = value.and_then(|value| value.get::<bool>()) else {
                return;
            };
            if window.visible_dialog().is_some() || state.typing_path() {
                return;
            }
            action.set_state(&on.to_variant());
            state.set_single(on);
        })
        .build();

    // Ctrl+D: the active panel's folder becomes a favourite (as in GNOME Files).
    let state_weak = Rc::downgrade(state);
    let window_weak = window.downgrade();
    let add_favourite = gio::ActionEntry::builder("add-favourite")
        .activate(move |_, _, _| {
            let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade()) else {
                return;
            };
            if window.visible_dialog().is_none()
                && !state.typing_path()
                && !state.panels[state.active.get()].is_waiting()
                && let Some(folder) = state.panels[state.active.get()].folder()
            {
                state.sidebar.add_folder(&folder);
            }
        })
        .build();

    // Connect to Server… (main menu, the strip under the Network list and
    // its right-click menu): once connected, the active panel goes there
    // and the address joins the recent ones.
    let state_weak = Rc::downgrade(state);
    let window_weak = window.downgrade();
    let connect_server = gio::ActionEntry::builder("connect-server")
        .activate(move |_, _, _| {
            let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade()) else {
                return;
            };
            if window.visible_dialog().is_some() || state.typing_path() {
                return;
            }
            state.panels[state.active.get()].close_search();
            let recent = state.settings.borrow().recent_servers.clone();
            let on_connected = Rc::downgrade(&state);
            let on_forget = Rc::downgrade(&state);
            network::present_connect(
                &state.panels_box,
                &recent,
                move |address, target| {
                    if let Some(state) = on_connected.upgrade() {
                        state.change_recent_servers(|recent| network::remember_server(recent, address));
                        state.go_to_target(state.active.get(), target);
                        state.focus_panel();
                    }
                },
                move |address| {
                    if let Some(state) = on_forget.upgrade() {
                        state.change_recent_servers(|recent| network::forget_server(recent, address));
                    }
                },
            );
        })
        .build();

    // Ctrl+R: the active panel reads its folder again (as in GNOME Files).
    let state_weak = Rc::downgrade(state);
    let window_weak = window.downgrade();
    let reload = gio::ActionEntry::builder("reload")
        .activate(move |_, _, _| {
            let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade()) else {
                return;
            };
            if state.typing_path() || window.visible_dialog().is_some() {
                return;
            }
            state.panels[state.active.get()].reload();
        })
        .build();
    window.add_action_entries([
        show_hidden, edit, terminal, favourites, single_panel, add_favourite, connect_server, reload,
    ]);
    app.set_accels_for_action("win.reload", &["<Control>r"]);
    add_file_actions(window, state);
    app.set_accels_for_action("win.show-hidden", &["<Control>h"]);
    app.set_accels_for_action("win.add-favourite", &["<Control>d"]);
    app.set_accels_for_action("win.edit", &["F4"]);
    app.set_accels_for_action("win.terminal", &["<Shift>F4"]);
}

// --- File operations (F2, F5, F6, F7, F8/Delete, Shift+F8/Shift+Delete) ---

/// The file operation actions. They act on the active panel and do nothing
/// while a dialog is open or the panel waits for a slow folder (its files
/// are out of sight; the function-key bar's buttons come here too).
fn add_file_actions(window: &adw::ApplicationWindow, state: &Rc<State>) {
    let entry = |name: &str, run: fn(&Rc<State>, &Rc<Panel>)| {
        let state_weak = Rc::downgrade(state);
        let window_weak = window.downgrade();
        gio::ActionEntry::builder(name)
            .activate(move |_, _, _| {
                let (Some(state), Some(window)) = (state_weak.upgrade(), window_weak.upgrade())
                else {
                    return;
                };
                let panel = state.panels[state.active.get()].clone();
                if window.visible_dialog().is_none()
                    && !state.sidebar.has_focus()
                    && !panel.is_waiting()
                {
                    panel.close_search();
                    run(&state, &panel);
                }
            })
            .build()
    };
    window.add_action_entries([
        entry("view", |state, _| state.toggle_preview()),
        entry("copy", |state, panel| start_transfer(state, panel, Kind::Copy)),
        entry("move", |state, panel| start_transfer(state, panel, Kind::Move)),
        entry("mkdir", new_folder),
        entry("rename", rename),
        entry("delete", move_to_trash),
        entry("delete-permanently", |state, panel| {
            delete_permanently(state, Some(panel), panel.files_to_act_on(), false)
        }),
    ]);
}

impl State {
    /// Shows `text` as it is (file names may contain "&" or "<").
    fn toast(&self, text: &str) {
        let toast = adw::Toast::new(text);
        toast.set_use_markup(false);
        self.toasts.add_toast(toast);
    }

    /// Shows `problem` as an error toast with Details, and logs it.
    fn report(&self, problem: Problem) {
        report::show(&self.toasts, problem);
    }

    /// Shows `text` with an Undo button that runs `undo`.
    fn toast_with_undo(&self, text: &str, undo: impl Fn() + 'static) {
        let toast = adw::Toast::builder().title(text).button_label("_Undo").build();
        toast.set_use_markup(false);
        toast.connect_button_clicked(move |_| undo());
        self.toasts.add_toast(toast);
    }
}

/// The names to show for `files`.
fn names_of(files: &[gio::File]) -> Vec<String> {
    files.iter().map(file_name).collect()
}

/// The name to show for `file`.
fn file_name(file: &gio::File) -> String {
    file.basename()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.parse_name().into())
}

impl State {
    /// After files were created, renamed, moved or deleted: panels whose
    /// folder is not watched (network shares) read it again, so the change
    /// shows at once (see `Panel::reread_if_unwatched`).
    /// Looks again at the share folders in the panels on screen whose last
    /// read is older than `min_age` (see `build`).
    /// Also makes sure local folders on screen are still there: one
    /// above may have been deleted or renamed, which no watch reports.
    fn check_shares(&self, min_age: Duration) {
        for (panel, slot) in self.panels.iter().zip(&self.slots) {
            if slot.is_visible() {
                panel.check_share(min_age);
                panel.verify_folder();
            }
        }
    }

    /// New file types were installed: what is remembered is forgotten and
    /// the shown folders are read again, so icons and types are up to date.
    fn new_file_types(&self) {
        self.listings.forget_all();
        for panel in &self.panels {
            panel.reread_types();
        }
    }

    /// While a copy or move runs, a panel showing its destination share
    /// fills in as files arrive (a local one does by itself): at most
    /// every few seconds, and only after another file has arrived.
    fn fill_in(&self, id: JobId, progress: &crate::ops::transfer::Progress) {
        let transfers = self.transfers.borrow();
        let Some(transfer) = transfers.get(&id) else {
            return;
        };
        if progress.files_done <= transfer.files_seen.get() {
            return;
        }
        for panel in &self.panels {
            if panel.folder().is_some_and(|shown| shown.equal(&transfer.dest_dir)) {
                panel.check_share(FILL_IN_EVERY);
            }
        }
        transfer.files_seen.set(progress.files_done);
    }

    fn reread_unwatched(&self) {
        for panel in &self.panels {
            panel.reread_if_unwatched();
        }
    }
}

/// Runs `then` with `panel` if it still shows `folder`.
fn if_showing(panel: &Panel, folder: &Option<gio::File>, then: impl FnOnce(&Panel)) {
    if let (Some(shown), Some(folder)) = (panel.folder(), folder)
        && shown.equal(folder)
    {
        then(panel);
    }
}

/// `if_showing` for files that may be in no panel at all (picked in the
/// quick folder's stack while no panel shows that folder).
fn if_shown(panel: &Option<Rc<Panel>>, folder: &Option<gio::File>, then: impl FnOnce(&Panel)) {
    if let Some(panel) = panel {
        if_showing(panel, folder, then);
    }
}

/// In the Network list nothing can be created, renamed or deleted: says
/// so with a plain toast (rather than GIO's raw error) and returns true.
fn refused_in_network(state: &State, panel: &Panel) -> bool {
    let refused = panel.is_network_list();
    if refused {
        state.toast(dialogs::NETWORK_LIST_READ_ONLY);
    }
    refused
}

/// F7: asks for a name and creates that folder in the active panel.
fn new_folder(state: &Rc<State>, panel: &Rc<Panel>) {
    if refused_in_network(state, panel) {
        return;
    }
    let Some(folder) = panel.folder() else {
        return;
    };
    let (parent, existing) = (state.panels_box.clone(), panel.names());
    let state = state.clone();
    let panel = panel.clone();
    dialogs::new_folder(&parent, existing, move |name| {
        let (state, panel, folder) = (state.clone(), panel.clone(), folder.clone());
        glib::spawn_future_local(async move {
            let made = ops::make_folder(&folder, &name).await;
            state.reread_unwatched();
            match made {
                Ok(created) => if_showing(&panel, &Some(folder), |panel| {
                    panel.put_cursor_on(created.basename().unwrap_or_default())
                }),
                Err(error) => {
                    let summary = format!("Could not create “{name}”: {}", dialogs::reason(&error));
                    state.report(
                        Problem::new(&summary, &dialogs::attempt::new_folder(&name))
                            .file(label::FOLDER, &folder)
                            .error(&error),
                    )
                }
            }
        });
    });
}

/// The right-click menu's New Text File… (on empty space or ".."; no key):
/// asks for a name and creates an empty file of it in the panel's folder,
/// then puts the cursor on it, as New Folder does.
fn new_text_file(state: &Rc<State>, panel: &Rc<Panel>) {
    if refused_in_network(state, panel) {
        return;
    }
    let Some(folder) = panel.folder() else {
        return;
    };
    let (parent, existing) = (state.panels_box.clone(), panel.names());
    let state = state.clone();
    let panel = panel.clone();
    dialogs::new_text_file(&parent, existing, move |name| {
        let (state, panel, folder) = (state.clone(), panel.clone(), folder.clone());
        glib::spawn_future_local(async move {
            let made = ops::make_file(&folder, &name).await;
            state.reread_unwatched();
            match made {
                Ok(created) => if_showing(&panel, &Some(folder), |panel| {
                    panel.put_cursor_on(created.basename().unwrap_or_default())
                }),
                Err(error) => {
                    let summary = format!("Could not create “{name}”: {}", dialogs::reason(&error));
                    state.report(
                        Problem::new(&summary, &dialogs::attempt::new_file(&name))
                            .file(label::FOLDER, &folder)
                            .error(&error),
                    )
                }
            }
        });
    });
}

/// F2: renames the file under the cursor (never the marked files).
fn rename(state: &Rc<State>, panel: &Rc<Panel>) {
    if refused_in_network(state, panel) {
        return;
    }
    let Some(info) = panel.cursor_entry() else {
        return;
    };
    let Some(file) = entry_file(&info) else {
        return;
    };
    let old = info.display_name().to_string();
    let is_folder = info.file_type() == gio::FileType::Directory;
    rename_file(state, Some(panel), file, old, is_folder, panel.names());
}

/// Asks for the new name of `file` (now called `old`), renames it and
/// offers Undo. `panel` is the panel showing it, whose cursor follows it;
/// None for a file picked in the quick folder's stack that no panel
/// shows. `existing`: the names in its folder.
fn rename_file(
    state: &Rc<State>,
    panel: Option<&Rc<Panel>>,
    file: gio::File,
    old: String,
    is_folder: bool,
    existing: HashSet<String>,
) {
    let parent = state.panels_box.clone();
    let state = state.clone();
    let panel = panel.cloned();
    dialogs::rename(&parent, &old.clone(), is_folder, existing, move |new| {
        if new == old {
            return;
        }
        let (state, panel, file, old) = (state.clone(), panel.clone(), file.clone(), old.clone());
        glib::spawn_future_local(async move {
            let renamed = match ops::rename(&file, &new).await {
                Ok(renamed) => renamed,
                Err(error) => {
                    let reason = dialogs::reason(&error);
                    let summary = format!("Could not rename “{old}”: {reason}");
                    return state.report(
                        Problem::new(&summary, &dialogs::attempt::rename(&old, &new))
                            .file(label::FILE, &file)
                            .error(&error),
                    );
                }
            };
            let folder = renamed.parent();
            state.reread_unwatched();
            if_shown(&panel, &folder, |panel| {
                panel.put_cursor_on(renamed.basename().unwrap_or_default())
            });
            let state_weak = Rc::downgrade(&state);
            let panel_weak = panel.as_ref().map(Rc::downgrade);
            state.toast_with_undo(&dialogs::renamed(&old, &new), move || {
                let Some(state) = state_weak.upgrade() else {
                    return;
                };
                let panel = panel_weak.as_ref().and_then(|panel| panel.upgrade());
                let (renamed, old, new, folder) =
                    (renamed.clone(), old.clone(), new.clone(), folder.clone());
                glib::spawn_future_local(async move {
                    let back = ops::rename(&renamed, &old).await;
                    state.reread_unwatched();
                    match back {
                        Ok(back) => if_shown(&panel, &folder, |panel| {
                            panel.put_cursor_on(back.basename().unwrap_or_default())
                        }),
                        Err(error) => {
                            let summary =
                                format!("Could not rename “{new}” back: {}", dialogs::reason(&error));
                            state.report(
                                Problem::new(&summary, &dialogs::attempt::rename_back(&new, &old))
                                    .file(label::FILE, &renamed)
                                    .error(&error),
                            )
                        }
                    }
                });
            });
        });
    });
}

/// F8, Delete: asks, then moves the marked files (or the one under the
/// cursor) to the trash; the toast's Undo brings them back. In a location
/// without a trash only the Delete Permanently question is asked instead,
/// so there is never a second question.
fn move_to_trash(state: &Rc<State>, panel: &Rc<Panel>) {
    ask_to_trash(state, Some(panel), panel.files_to_act_on());
}

/// Asks, then moves `files` to the trash (see above). `panel` is the panel
/// showing them, whose marks and cursor follow; None for a file picked in
/// the quick folder's stack that no panel shows (here and in the
/// functions below).
fn ask_to_trash(state: &Rc<State>, panel: Option<&Rc<Panel>>, files: Vec<gio::File>) {
    if files.is_empty() || panel.is_some_and(|panel| refused_in_network(state, panel)) {
        return;
    }
    let state = state.clone();
    let panel = panel.cloned();
    glib::spawn_future_local(async move {
        if !ops::can_trash(&files).await {
            return delete_permanently(&state, panel.as_ref(), files, true);
        }
        let names: Vec<String> = files.iter().map(file_name).collect();
        let parent = state.panels_box.clone();
        dialogs::confirm_trash(&parent, &names, move || {
            trash_files(&state, panel.clone(), files.clone())
        });
    });
}

/// Moves `files` to the trash and offers Undo. Files that turn out to have
/// no trash after all can be deleted permanently instead.
fn trash_files(state: &Rc<State>, panel: Option<Rc<Panel>>, files: Vec<gio::File>) {
    let folder = panel.as_ref().and_then(|panel| panel.folder());
    let neighbour = panel.as_ref().and_then(|panel| panel.neighbour_after(&files));
    let state = state.clone();
    glib::spawn_future_local(async move {
        let outcome = ops::trash(&files).await;
        state.reread_unwatched();
        // Nothing left (all failed, or the location has no trash): marks and
        // cursor stay, for another try or the Delete Permanently dialog.
        if !outcome.trashed.is_empty() {
            if_shown(&panel, &folder, |panel| {
                panel.clear_marks();
                if let Some(name) = neighbour {
                    panel.put_cursor_on(name);
                }
            });
        }

        let trashed_names: Vec<String> =
            outcome.trashed.iter().map(|item| file_name(&item.original)).collect();
        let failed_names: Vec<String> =
            outcome.failed.iter().map(|(file, _)| file_name(file)).collect();
        let reason =
            outcome.failed.first().map(|(_, error)| dialogs::reason(error)).unwrap_or_default();
        let text = dialogs::trashed(&trashed_names, &failed_names, &reason);
        let mut problem = Problem::new(&text, &dialogs::attempt::trash(&names_of(&files)));
        for (file, error) in &outcome.failed {
            problem = problem.failure(file, error);
        }
        if !outcome.trashed.is_empty() {
            // The toast has Undo; the details of what failed go to the log.
            if !outcome.failed.is_empty() {
                report::record(&problem);
            }
            let state_weak = Rc::downgrade(&state);
            let panel_weak = panel.as_ref().map(Rc::downgrade);
            let trashed = outcome.trashed;
            state.toast_with_undo(&text, move || {
                if let Some(state) = state_weak.upgrade() {
                    let panel = panel_weak.as_ref().and_then(|panel| panel.upgrade());
                    restore(state, panel, trashed.clone());
                }
            });
        } else if !outcome.failed.is_empty() {
            state.report(problem);
        }

        if !outcome.unsupported.is_empty() {
            delete_permanently(&state, panel.as_ref(), outcome.unsupported, true);
        }
    });
}

/// Undo of a trash operation: moves the files back from the trash.
fn restore(state: Rc<State>, panel: Option<Rc<Panel>>, trashed: Vec<ops::Trashed>) {
    glib::spawn_future_local(async move {
        let (restored, failed) = match ops::restore(&trashed).await {
            Ok(result) => result,
            Err(error) => {
                let reason = dialogs::reason(&error);
                let summary = format!("Could not look into the trash: {reason}");
                return state.report(
                    Problem::new(&summary, dialogs::attempt::LOOK_INTO_TRASH).error(&error),
                );
            }
        };
        state.reread_unwatched();
        if let Some(first) = restored.first() {
            if_shown(&panel, &first.parent(), |panel| {
                panel.put_cursor_on(first.basename().unwrap_or_default())
            });
        }
        if let Some((_, error)) = failed.first() {
            let names: Vec<String> = failed.iter().map(|(file, _)| file_name(file)).collect();
            let reason = dialogs::reason(error);
            let summary = dialogs::failed(&names, "restore", "restored", &reason);
            let originals: Vec<String> =
                trashed.iter().map(|item| file_name(&item.original)).collect();
            let mut problem = Problem::new(&summary, &dialogs::attempt::restore(&originals));
            for (file, error) in &failed {
                problem = problem.failure(file, error);
            }
            state.report(problem);
        }
    });
}

/// Shift+F8, Shift+Delete (and trash-less locations): deletes `files` for
/// good, folders with their contents, after asking. There is no undo.
fn delete_permanently(state: &Rc<State>, panel: Option<&Rc<Panel>>, files: Vec<gio::File>, no_trash: bool) {
    if files.is_empty() || panel.is_some_and(|panel| refused_in_network(state, panel)) {
        return;
    }
    let names: Vec<String> = files.iter().map(file_name).collect();
    let parent = state.panels_box.clone();
    let state = state.clone();
    let panel = panel.cloned();
    dialogs::confirm_delete(&parent, &names, no_trash, move || {
        delete_now(&state, panel.clone(), files.clone());
    });
}

/// Deletes `files` for good, already asked. Files still open elsewhere
/// (Busy: a video player playing it, or another computer on a share) get
/// a toast saying so with Try Again, which deletes just those, unasked.
fn delete_now(state: &Rc<State>, panel: Option<Rc<Panel>>, files: Vec<gio::File>) {
    let state = state.clone();
    let folder = panel.as_ref().and_then(|panel| panel.folder());
    let neighbour = panel.as_ref().and_then(|panel| panel.neighbour_after(&files));
    glib::spawn_future_local(async move {
        let mut failed = Vec::new();
        for file in &files {
            if let Err(error) = ops::delete_recursively(file).await {
                failed.push((file.clone(), error));
            }
        }
        state.reread_unwatched();
        if_shown(&panel, &folder, |panel| {
            panel.clear_marks();
            if let Some(name) = neighbour {
                panel.put_cursor_on(name);
            }
        });
        let Some((_, error)) = failed.first() else {
            return;
        };
        let names: Vec<String> = failed.iter().map(|(file, _)| file_name(file)).collect();
        let busy = failed.iter().all(|(_, error)| error.matches(gio::IOErrorEnum::Busy));
        let summary = if busy {
            dialogs::still_open(&names)
        } else {
            dialogs::failed(&names, "delete", "deleted", &dialogs::reason(error))
        };
        let mut problem = Problem::new(&summary, &dialogs::attempt::delete(&names_of(&files)));
        for (file, error) in &failed {
            problem = problem.failure(file, error);
        }
        if busy {
            let again: Vec<gio::File> = failed.into_iter().map(|(file, _)| file).collect();
            let (weak_state, weak_panel) = (Rc::downgrade(&state), panel.as_ref().map(Rc::downgrade));
            report::show_with_retry(&state.toasts, problem, move || {
                if let Some(state) = weak_state.upgrade() {
                    let panel = weak_panel.as_ref().and_then(|panel| panel.upgrade());
                    delete_now(&state, panel, again.clone());
                }
            });
        } else {
            state.report(problem);
        }
    });
}

// --- Copy and move (F5, F6) ---

/// What the window remembers about a running copy or move, for when it ends.
struct Transfer {
    kind: Kind,
    /// The names of the files asked for, and of the destination folder.
    names: Vec<String>,
    dest_name: String,
    dest_dir: gio::File,
    /// The panel the files came from, and the folder it showed then (none
    /// for files dropped from another app).
    panel: Option<Rc<Panel>>,
    folder: Option<gio::File>,
    sources: Vec<gio::File>,
    /// The file the cursor was on, and where it goes if that one moves away.
    cursor: Option<gio::File>,
    neighbour: Option<PathBuf>,
    /// How many files had arrived when the destination was last looked
    /// at while the job ran (`fill_in`).
    files_seen: Cell<u64>,
}

/// The details of a copy or move that did not go through completely: the
/// files asked for, where to, and every file that failed with its reason.
fn transfer_problem(text: &str, transfer: &Transfer, summary: &Summary) -> Problem {
    let attempted = dialogs::attempt::transfer(transfer.kind, &transfer.names, &transfer.dest_name);
    let sources: Vec<String> = transfer.sources.iter().map(report::location).collect();
    let result = dialogs::transfer_result(summary.done.len(), summary.skipped, summary.incomplete);
    let mut problem = Problem::new(text, &attempted)
        .file(label::DESTINATION, &transfer.dest_dir)
        .fact(label::SOURCES, &sources.join("\n"))
        .fact(label::RESULT, &result);
    if let Some(error) = &summary.stopped {
        problem = problem.error(error);
    }
    for (file, error) in &summary.failed {
        problem = problem.failure(file, error);
    }
    problem
}

/// The name clash question on screen: whose it is, and the line back to the
/// waiting worker (taken once answered).
struct PendingConflict {
    id: JobId,
    reply: Rc<RefCell<Option<mpsc::Sender<Answer>>>>,
    dialog: adw::AlertDialog,
}

/// F5, F6: asks, then copies or moves the marked files (or the one under
/// the cursor) into the other panel's folder.
fn start_transfer(state: &Rc<State>, panel: &Rc<Panel>, kind: Kind) {
    transfer_to_other_panel(state, panel, kind, panel.files_to_act_on());
}

/// Asks, then copies or moves `sources` from `panel` into the other panel's folder.
fn transfer_to_other_panel(state: &Rc<State>, panel: &Rc<Panel>, kind: Kind, sources: Vec<gio::File>) {
    if sources.is_empty() {
        return;
    }
    let other = &state.panels[1 - state.active.get()];
    if let Some(server) = other.unreachable_server() {
        state.toast(&dialogs::unreachable_target(&server));
        return;
    }
    // Its folder is not there yet; the one underneath is out of sight.
    if other.is_waiting() {
        if let Some(on_its_way) = other.destination() {
            state.toast(&dialogs::still_loading(&file_name(&on_its_way)));
        }
        return;
    }
    let Some(dest_dir) = other.folder() else {
        return;
    };
    confirm_transfer(state, Some(panel.clone()), kind, sources, dest_dir);
}

/// Files dropped onto a panel: the same question and the same way on as
/// F5 and F6. The panel the files were dragged from (if any) is treated
/// like the active panel of F5 and F6: its marks go, its cursor moves on.
fn files_dropped(state: &Rc<State>, sources: Vec<gio::File>, dest_dir: gio::File, kind: Kind) {
    let window = state.panels_box.root().and_downcast::<adw::ApplicationWindow>();
    if window.is_some_and(|window| window.visible_dialog().is_some()) {
        return;
    }
    let origin = origin_panel(state, &sources);
    confirm_transfer(state, origin, kind, sources, dest_dir);
}

/// The panel dragged `sources` come from: the one the drag started in; for
/// files from another app, a panel that shows their folder (if any).
fn origin_panel(state: &State, sources: &[gio::File]) -> Option<Rc<Panel>> {
    let parent = sources.first().and_then(|file| file.parent());
    let shows_sources = |panel: &&Rc<Panel>| {
        panel.folder().zip(parent.as_ref()).is_some_and(|(folder, parent)| folder.equal(parent))
    };
    (state.panels.iter())
        .find(|panel| panel.is_dragging() && shows_sources(panel))
        .or_else(|| state.panels.iter().find(shows_sources))
        .cloned()
}

/// Files dropped onto Trash in the sidebar: the same question and Undo as
/// F8, for the panel they come from. (Both work on a panel, so files from
/// another app's folder that no panel shows are turned away.)
fn trash_dropped(state: &Rc<State>, sources: Vec<gio::File>) {
    let window = state.panels_box.root().and_downcast::<adw::ApplicationWindow>();
    if window.is_some_and(|window| window.visible_dialog().is_some()) {
        return;
    }
    match origin_panel(state, &sources) {
        Some(panel) => ask_to_trash(state, Some(&panel), sources),
        None => state.toast(dialogs::TRASH_DROP_FROM_PANELS_ONLY),
    }
}

/// Asks, then copies or moves `sources` into `dest_dir`. `origin` is the
/// panel they come from, if they come from one.
fn confirm_transfer(
    state: &Rc<State>,
    origin: Option<Rc<Panel>>,
    kind: Kind,
    sources: Vec<gio::File>,
    dest_dir: gio::File,
) {
    confirm_transfer_then(state, origin, kind, sources, dest_dir, || {});
}

/// `confirm_transfer`, running `then` once the operation has been started
/// (pasting cut files then empties the clipboard).
fn confirm_transfer_then(
    state: &Rc<State>,
    origin: Option<Rc<Panel>>,
    kind: Kind,
    sources: Vec<gio::File>,
    dest_dir: gio::File,
    then: impl Fn() + 'static,
) {
    // Nothing goes into the Network list, and what it lists are no files
    // to copy (F5, F6, drops and Paste all come here).
    let from_network =
        sources.iter().any(|file| file.parent().is_some_and(|parent| network::is_network_list(&parent)));
    if network::is_network_list(&dest_dir) || from_network {
        return state.toast(dialogs::NETWORK_LIST_READ_ONLY);
    }
    let names: Vec<String> = sources.iter().map(file_name).collect();
    let dest_name = file_name(&dest_dir);
    let location = dest_dir.parse_name();
    let parent = state.panels_box.clone();
    let state = state.clone();
    dialogs::confirm_transfer(&parent, kind, &names.clone(), &dest_name.clone(), &location, move || {
        let request = Request { kind, sources: sources.clone(), dest_dir: dest_dir.clone() };
        let id = state.jobs.submit(request);
        let title = dialogs::transfer_title(kind, &names, &dest_name);
        state.operations.add(id, &title);
        let transfer = Transfer {
            kind,
            names: names.clone(),
            dest_name: dest_name.clone(),
            dest_dir: dest_dir.clone(),
            panel: origin.clone(),
            folder: origin.as_ref().and_then(|panel| panel.folder()),
            sources: sources.clone(),
            cursor: (origin.as_ref())
                .and_then(|panel| panel.cursor_entry())
                .and_then(|info| entry_file(&info)),
            neighbour: origin.as_ref().and_then(|panel| panel.neighbour_after(&sources)),
            files_seen: Cell::new(0),
        };
        state.transfers.borrow_mut().insert(id, transfer);
        then();
    });
}

// --- Right-click menu and clipboard ---

/// Shows the right-click menu of panel `index` for `target`. The panel
/// becomes the active one; ".." and empty space get the folder's menu.
fn show_menu(state: &Rc<State>, index: usize, target: MenuTarget) {
    let window = state.panels_box.root().and_downcast::<adw::ApplicationWindow>();
    if window.is_some_and(|window| window.visible_dialog().is_some()) {
        return;
    }
    let panel = state.panels[index].clone();
    if panel.is_waiting() {
        return;
    }
    panel.close_search();
    if state.active.get() != index || state.sidebar.has_focus() {
        state.activate(index, true);
    }
    let on = match target.entry.as_ref().map(network::kind_of) {
        None => menu::On::Background,
        Some(network::RowKind::Folder) => menu::On::Folder,
        Some(network::RowKind::Pointer(_)) => menu::On::Pointer,
        Some(network::RowKind::File) => menu::On::File,
    };
    let context = menu::Context {
        on,
        count: target.files.len(),
        can_paste: state.clipboard.has_files(),
        network: panel.is_network_list(),
        zips: on == menu::On::File && !target.files.is_empty() && target.files.iter().all(is_zip),
        stack: false,
    };
    let at = target.at;
    let state_weak = Rc::downgrade(state);
    let panel_weak = Rc::downgrade(&panel);
    let on_closed = Rc::downgrade(state);
    menu::popup(
        panel.widget(),
        &context,
        &at,
        move |command| {
            if let (Some(state), Some(panel)) = (state_weak.upgrade(), panel_weak.upgrade()) {
                run_command(&state, &panel, &target, command);
            }
        },
        // Back to the list, unless the chosen item opened a dialog.
        move || {
            if let Some(state) = on_closed.upgrade()
                && !state.sidebar.has_focus()
            {
                state.focus_panel();
            }
        },
    );
}

/// Runs the right-click menu's `command` on `target` in `panel`, the same
/// way as its key (same questions, operations queue and toasts).
fn run_command(state: &Rc<State>, panel: &Rc<Panel>, target: &MenuTarget, command: Command) {
    let window = state.panels_box.root().and_downcast::<adw::ApplicationWindow>();
    // Nor once the panel has started waiting for a slow folder meanwhile.
    if window.is_some_and(|window| window.visible_dialog().is_some()) || panel.is_waiting() {
        return;
    }
    let files = target.files.clone();
    let clicked = target.entry.as_ref().and_then(entry_file);
    match command {
        // The clicked row has the cursor: these act on it, like their keys.
        Command::Open => panel.open_cursor(),
        Command::Preview => {
            if state.previewing.get().is_none() {
                state.toggle_preview();
            }
        }
        Command::Edit => state.edit(panel),
        Command::Rename => rename(state, panel),
        Command::OpenWith => {
            if let (Some(info), Some(file)) = (&target.entry, clicked) {
                open_with(state, info, &file);
            }
        }
        Command::Terminal => match clicked {
            Some(folder) => panel.open_terminal_in(&folder),
            None => panel.open_terminal(),
        },
        Command::Cut => state.clipboard.put(&files, true),
        Command::Copy => state.clipboard.put(&files, false),
        // ".." and empty space: the folder itself.
        Command::CopyPath if files.is_empty() => {
            copy_paths(state, panel, panel.folder().into_iter().collect())
        }
        Command::CopyPath => copy_paths(state, panel, files),
        Command::Paste => {
            if let Some(folder) = panel.folder() {
                paste(state, folder);
            }
        }
        Command::PasteInto => {
            if let Some(folder) = clicked {
                paste(state, folder);
            }
        }
        Command::CopyToOther => transfer_to_other_panel(state, panel, Kind::Copy, files),
        Command::MoveToOther => transfer_to_other_panel(state, panel, Kind::Move, files),
        Command::Trash => ask_to_trash(state, Some(panel), files),
        Command::Delete => delete_permanently(state, Some(panel), files, false),
        // A computer or share: the address it points to, as in GNOME Files.
        Command::AddFavourite => match target.entry.as_ref().map(network::kind_of) {
            Some(network::RowKind::Pointer(Some(address))) => {
                state.sidebar.add_folder(&gio::File::for_uri(&address))
            }
            _ => {
                if let Some(folder) = clicked {
                    state.sidebar.add_folder(&folder);
                }
            }
        },
        Command::NewFolder => new_folder(state, panel),
        Command::NewTextFile => new_text_file(state, panel),
        Command::Compress => {
            let single_is_folder = target.entry.as_ref().is_some_and(|info| info.file_type() == gio::FileType::Directory);
            compress(state, panel, files, single_is_folder)
        }
        Command::Extract => extract(state, panel, files),
        // Offered only in the quick folder's stack.
        Command::Reveal => {}
    }
}

/// Whether `file` is a .zip archive (by its name, as the menu decides
/// whether to offer Extract Here).
fn is_zip(file: &gio::File) -> bool {
    file.basename().is_some_and(|name| name.to_string_lossy().to_lowercase().ends_with(".zip"))
}

/// What a running Compress… or Extract Here needs to know when it ends.
struct ArchiveJob {
    kind: ArchiveKind,
    /// The names of the files asked for, and the files.
    names: Vec<String>,
    sources: Vec<gio::File>,
    /// The panel it was asked for in (none for a file picked in the quick
    /// folder's stack that no panel shows), and the files' folder, where
    /// the archive or what it unpacked into lands.
    panel: Option<Rc<Panel>>,
    folder: gio::File,
    /// Compress: the new archive's name.
    archive_name: Option<String>,
}

/// Compress…: asks for the archive's name, then packs `files` into it, in
/// the panel's folder beside them (as GNOME Files does).
/// `single_is_folder`: the one file asked for is a folder (for the name
/// suggested).
fn compress(state: &Rc<State>, panel: &Rc<Panel>, files: Vec<gio::File>, single_is_folder: bool) {
    if files.is_empty() || refused_in_network(state, panel) {
        return;
    }
    let Some(folder) = panel.folder() else {
        return;
    };
    compress_in(state, Some(panel), folder, panel.names(), files, single_is_folder);
}

/// Compress… for `files` in `folder`, which holds the names `existing`.
fn compress_in(
    state: &Rc<State>,
    panel: Option<&Rc<Panel>>,
    folder: gio::File,
    existing: HashSet<String>,
    files: Vec<gio::File>,
    single_is_folder: bool,
) {
    let names: Vec<String> = files.iter().map(file_name).collect();
    let suggested = dialogs::suggested_archive(&names, single_is_folder, |name| existing.contains(name));
    let (parent, state, panel) = (state.panels_box.clone(), state.clone(), panel.cloned());
    let taken = existing.clone();
    dialogs::compress(&parent, &names.clone(), &suggested, existing, move |typed| {
        let name = dialogs::archive_file_name(&typed);
        // Typed without ".zip", and with it the name is taken.
        if taken.contains(&name) {
            return state.toast(dialogs::NAME_TAKEN);
        }
        let request = archive::Request::Compress { sources: files.clone(), archive: folder.child(&name) };
        start_archive(&state, panel.as_ref(), &folder, request, &names, files.clone(), Some(name));
    });
}

/// Extract Here: unpacks the .zip `files` beside them, in the panel's folder.
fn extract(state: &Rc<State>, panel: &Rc<Panel>, files: Vec<gio::File>) {
    if files.is_empty() || refused_in_network(state, panel) {
        return;
    }
    let Some(folder) = panel.folder() else {
        return;
    };
    extract_in(state, Some(panel), folder, files);
}

/// Extract Here for the .zip `files` in `folder`.
fn extract_in(state: &Rc<State>, panel: Option<&Rc<Panel>>, folder: gio::File, files: Vec<gio::File>) {
    let names: Vec<String> = files.iter().map(file_name).collect();
    let request = archive::Request::Extract { archives: files.clone(), dest_dir: folder.clone() };
    start_archive(state, panel, &folder, request, &names, files, None);
}

/// Puts Compress or Extract Here in the operations queue.
fn start_archive(
    state: &Rc<State>,
    panel: Option<&Rc<Panel>>,
    folder: &gio::File,
    request: archive::Request,
    names: &[String],
    sources: Vec<gio::File>,
    archive_name: Option<String>,
) {
    let kind = request.kind();
    let id = state.jobs.submit(request);
    state.operations.add(id, &dialogs::archive_title(kind, names));
    let job = ArchiveJob {
        kind,
        names: names.to_vec(),
        sources,
        panel: panel.cloned(),
        folder: folder.clone(),
        archive_name,
    };
    state.archives.borrow_mut().insert(id, job);
}

/// Copy Path: puts the paths of `files` on the clipboard as text and
/// flashes "Copied" in `panel`'s path strip.
fn copy_paths(state: &State, panel: &Panel, files: Vec<gio::File>) {
    if files.is_empty() {
        return;
    }
    state.clipboard.put_text(&clipboard::path_text(&files));
    panel.flash_copied();
}

/// Open With…: lets the user choose the app to open `file` with.
fn open_with(state: &Rc<State>, info: &gio::FileInfo, file: &gio::File) {
    // The listing only knows the type from the name ("fast" content type).
    let content_type = info
        .attribute_string(gio::FILE_ATTRIBUTE_STANDARD_FAST_CONTENT_TYPE)
        .or_else(|| info.content_type())
        .map(|kind| kind.to_string())
        .unwrap_or_else(|| gio::content_type_guess(Some(info.name()), None::<&[u8]>).0.to_string());
    let state_weak = Rc::downgrade(state);
    openwith::present(&state.panels_box, file, &info.display_name(), &content_type, move |problem| {
        if let Some(state) = state_weak.upgrade() {
            state.report(problem);
        }
    });
}

/// Ctrl+V and Paste: copies the files on the clipboard into `dest`, or
/// moves them if they were cut, after the same question as F5 and F6.
/// After cut files have gone on their way, the clipboard is emptied (as in
/// GNOME Files), so a second paste has nothing to move.
fn paste(state: &Rc<State>, dest: gio::File) {
    let state = state.clone();
    glib::spawn_future_local(async move {
        let Some((files, cut)) = state.clipboard.files().await else {
            return state.toast(dialogs::NOTHING_TO_PASTE);
        };
        let files: Vec<gio::File> = files.into_iter().filter(crate::dnd::is_droppable).collect();
        let window = state.panels_box.root().and_downcast::<adw::ApplicationWindow>();
        if window.is_some_and(|window| window.visible_dialog().is_some()) {
            return;
        }
        match clipboard::plan_paste(cut, &files, &dest) {
            PastePlan::Nothing if files.is_empty() => state.toast(dialogs::NOTHING_TO_PASTE),
            PastePlan::Nothing => {}
            PastePlan::IntoItself => state.toast(dialogs::INTO_ITSELF),
            PastePlan::Transfer(kind) => {
                let origin = origin_panel(&state, &files);
                let clipboard = state.clipboard.clone();
                confirm_transfer_then(&state, origin, kind, files, dest, move || {
                    if cut {
                        clipboard.clear();
                    }
                });
            }
        }
    });
}

impl State {
    fn on_job_event(self: &Rc<Self>, event: jobs::Event) {
        match event {
            jobs::Event::Started(id) => self.operations.started(id),
            jobs::Event::Progress(id, progress) => {
                self.operations.update(id, &progress);
                self.fill_in(id, &progress);
            }
            jobs::Event::Conflict(id, conflict, reply) => self.ask_conflict(id, &conflict, reply),
            jobs::Event::Finished { id, outcome: jobs::Outcome::Transfer { summary, gone } } => {
                self.transfer_finished(id, &summary, &gone)
            }
            jobs::Event::Finished { id, outcome: jobs::Outcome::Archive(summary) } => {
                self.archive_finished(id, &summary)
            }
        }
    }

    /// Shows the name clash question; the worker waits for the answer.
    fn ask_conflict(self: &Rc<Self>, id: JobId, conflict: &Conflict, reply: mpsc::Sender<Answer>) {
        // Cancelled while the question was on its way.
        if self.jobs.is_cancelled(id) {
            let _ = reply.send(Answer { resolution: Resolution::Cancel, apply_to_all: false });
            return;
        }
        let Some(kind) = self.transfers.borrow().get(&id).map(|transfer| transfer.kind) else {
            return;
        };
        // The folder it is in: inside a merge, not the top destination.
        let dest = conflict
            .existing
            .file
            .parent()
            .map(|folder| file_name(&folder))
            .unwrap_or_default();
        let reply = Rc::new(RefCell::new(Some(reply)));
        let reply_inner = reply.clone();
        let state_weak = Rc::downgrade(self);
        let dialog = dialogs::conflict(&self.panels_box, kind, conflict, &dest, move |answer| {
            if let Some(reply) = reply_inner.take() {
                let _ = reply.send(answer);
            }
            if let Some(state) = state_weak.upgrade() {
                state.conflict.replace(None);
            }
        });
        self.conflict.replace(Some(PendingConflict { id, reply, dialog }));
    }

    /// The cancel button of operation `id` in the operations list.
    fn cancel_transfer(&self, id: JobId) {
        self.jobs.cancel(id);
        self.operations.cancelling(id);
        // A question still open for it is answered with Cancel and closed.
        let pending = self.conflict.borrow_mut().take_if(|pending| pending.id == id);
        if let Some(pending) = pending {
            if let Some(reply) = pending.reply.take() {
                let _ = reply.send(Answer { resolution: Resolution::Cancel, apply_to_all: false });
            }
            pending.dialog.force_close();
        }
    }

    fn transfer_finished(&self, id: JobId, summary: &Summary, gone: &[gio::File]) {
        self.operations.remove(id);
        let Some(transfer) = self.transfers.borrow_mut().remove(&id) else {
            return;
        };
        let text = dialogs::transferred(summary, &transfer.names, &transfer.dest_name);
        if summary.failed.is_empty() && summary.stopped.is_none() && summary.incomplete == 0 {
            self.toast(&text);
        } else {
            self.report(transfer_problem(&text, &transfer, summary));
        }

        // A panel in a folder that was moved (or inside one) goes to its
        // new place, as GNOME Files's views follow a moved folder. The
        // moved items keep their names unless a clash renamed them.
        if transfer.kind == Kind::Move {
            for source in &transfer.sources {
                let name = source.basename();
                if let Some(dest) = summary.done.iter().find(|dest| dest.basename() == name) {
                    for panel in &self.panels {
                        panel.moved(source, dest);
                    }
                }
            }
        }

        // The panels showing where the files went or came from read it
        // again even where watched (see `Panel::reread`: GTK's watching
        // misses sizes and sometimes files); other unwatched ones as usual.
        for panel in &self.panels {
            let Some(shown) = panel.folder() else {
                continue;
            };
            if shown.equal(&transfer.dest_dir) || transfer.folder.as_ref().is_some_and(|from| shown.equal(from)) {
                panel.reread();
            } else {
                panel.reread_if_unwatched();
            }
        }

        // In the panel the files came from, the marks of the files that were
        // acted on go (others marked meanwhile stay), and if the file under
        // the cursor moved away, the cursor goes to its neighbour.
        if let Some(origin) = transfer.panel.as_ref().filter(|_| !summary.done.is_empty()) {
            if_showing(origin, &transfer.folder, |panel| {
                panel.unmark(&transfer.sources);
                if let (Some(cursor), Some(neighbour)) = (&transfer.cursor, transfer.neighbour)
                    && gone.iter().any(|file| file.equal(cursor))
                {
                    panel.put_cursor_on(neighbour);
                }
            });
        }

        if self.quitting.get() && self.running() == 0 {
            self.close_window();
        }
    }

    /// How many operations are queued or running.
    fn running(&self) -> usize {
        self.transfers.borrow().len() + self.archives.borrow().len()
    }

    /// Compress… or Extract Here has ended: says how (the details if
    /// something failed), and puts the panel's cursor on what was made.
    fn archive_finished(&self, id: JobId, summary: &archive::Summary) {
        self.operations.remove(id);
        let Some(job) = self.archives.borrow_mut().remove(&id) else {
            return;
        };
        let made: Vec<String> = summary.created.iter().map(file_name).collect();
        let text = dialogs::archived(
            job.kind,
            &job.names,
            &made,
            summary.failed.len(),
            summary.cancelled,
            summary.stopped.as_ref(),
        );
        if summary.failed.is_empty() && summary.stopped.is_none() {
            self.toast(&text);
        } else {
            let attempted = dialogs::attempt::archive(job.kind, &job.names, job.archive_name.as_deref());
            let sources: Vec<String> = job.sources.iter().map(report::location).collect();
            let mut problem = Problem::new(&text, &attempted)
                .file(label::FOLDER, &job.folder)
                .fact(label::SOURCES, &sources.join("\n"));
            if let Some(error) = &summary.stopped {
                problem = problem.error(error);
            }
            for (what, error) in &summary.failed {
                problem = problem.failure_named(what, error);
            }
            self.report(problem);
        }
        // The cursor goes to what was made, once it shows (`put_cursor_on`).
        if let Some(first) = summary.created.first().filter(|_| !summary.cancelled) {
            let name = first.basename().unwrap_or_default();
            if_shown(&job.panel, &Some(job.folder.clone()), |panel| panel.put_cursor_on(name.clone()));
        }
        // Read again even where watched: the archive (or a file unpacked
        // from one) grew after it appeared, which GTK's listing misses.
        for panel in &self.panels {
            if panel.folder().is_some_and(|shown| shown.equal(&job.folder)) {
                panel.reread();
            }
        }
        if self.quitting.get() && self.running() == 0 {
            self.close_window();
        }
    }

    /// Closing the window while operations run: asks, and if told to stop
    /// them, closes once the worker has stopped.
    fn ask_quit(self: &Rc<Self>, running: usize) {
        self.asking_quit.set(true);
        let state_weak = Rc::downgrade(self);
        dialogs::confirm_quit(&self.panels_box, running, move |quit| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            state.asking_quit.set(false);
            if !quit {
                return;
            }
            state.quitting.set(true);
            let ids: Vec<JobId> =
                state.transfers.borrow().keys().chain(state.archives.borrow().keys()).copied().collect();
            for id in ids {
                state.cancel_transfer(id);
            }
            // Everything may have ended while the question was open.
            if state.running() == 0 {
                state.close_window();
            }
        });
    }

    fn close_window(&self) {
        if let Some(window) = self.panels_box.root().and_downcast::<gtk::Window>() {
            window.close();
        }
    }
}

/// How often share folders on screen are looked at again while the window
/// is in front, and how old their last read must be when it comes back.
/// An app installed brings new file types (a new editor knows a new
/// kind of file), so the shown folders are read again once things have
/// settled (`NEW_TYPES_AFTER`), as GNOME Files does when the installed
/// apps change. Rare, so cheap.
fn watch_new_file_types(state: &Rc<State>) {
    // GIO reports a change only once the list of apps has been read since
    // its last report, so it is read once now and again after each one
    // (on a worker: it reads the apps' files).
    let arm = || drop(gio::spawn_blocking(|| drop(gio::AppInfo::all())));
    arm();
    let waiting: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
    let state_weak = Rc::downgrade(state);
    state.apps.connect_changed(move |_| {
        arm();
        if let Some(earlier) = waiting.take() {
            earlier.remove();
        }
        let (state_weak, done) = (state_weak.clone(), waiting.clone());
        let source = glib::timeout_add_local_once(NEW_TYPES_AFTER, move || {
            done.replace(None);
            if let Some(state) = state_weak.upgrade() {
                state.new_file_types();
            }
        });
        waiting.replace(Some(source));
    });
}

/// How long after apps were installed or removed the folders are read
/// again: an install changes several files one after another, and GIO
/// notices a changed list of file types only within 5 seconds.
const NEW_TYPES_AFTER: Duration = Duration::from_secs(6);

const SHARE_CHECK_EVERY: Duration = Duration::from_secs(30);
const SHARE_CHECK_ON_RETURN: Duration = Duration::from_secs(10);
/// How often a destination share fills in while a copy into it runs.
const FILL_IN_EVERY: Duration = Duration::from_secs(3);

const DEVELOPER: &str = "Sebastian Knopp";

/// The line from the film "Superstau" that the app's name comes from.
const SUPERSTAU_QUOTE: &str = "„Der Mann hat doch Recht, vor allem hat er Argumente. \
     Der hat den Katastrophenstau im Winter 72 mitgemacht!“";

fn about_dialog() -> adw::AboutDialog {
    // Only here is the app called by its full name, "Der Kommander".
    let dialog = adw::AboutDialog::builder()
        .application_name("Der Kommander")
        .application_icon(crate::APP_ID)
        .version(env!("CARGO_PKG_VERSION"))
        .comments("A two-panel file manager in the GNOME Files look")
        .developer_name(DEVELOPER)
        .developers([DEVELOPER])
        .website("https://github.com/sebastianknopp/kommander")
        .license_type(gtk::License::Gpl30)
        .build();
    add_superstau_egg(&dialog);
    dialog
}

/// Puts three cars under the developer's name; clicking them swaps them for
/// the Superstau quote. AdwAboutDialog has no slot for extra widgets, so this
/// finds the name label in its widget tree. If a future libadwaita lays the
/// dialog out differently, the cars are simply left out.
fn add_superstau_egg(dialog: &adw::AboutDialog) {
    // The dialog only parents its content when presented, so start the
    // search from the content itself.
    let Some(name_label) = dialog.child().and_then(|c| find_label(&c, DEVELOPER)) else {
        return;
    };
    let Some(parent) = name_label.parent().and_downcast::<gtk::Box>() else {
        return;
    };

    let quote = gtk::Label::builder()
        .label(SUPERSTAU_QUOTE)
        .wrap(true)
        .justify(gtk::Justification::Center)
        .max_width_chars(42)
        .visible(false)
        .css_classes(["superstau-quote", "dim-label"])
        .build();
    let cars = gtk::Button::builder()
        .label("🚗 🚗 🚗")
        .halign(gtk::Align::Center)
        .css_classes(["flat"])
        .build();
    cars.connect_clicked(glib::clone!(
        #[weak]
        quote,
        move |cars| {
            cars.set_visible(false);
            quote.set_visible(true);
        }
    ));

    parent.insert_child_after(&cars, Some(&name_label));
    parent.insert_child_after(&quote, Some(&cars));
}

/// First label (depth-first) showing exactly `text`.
fn find_label(root: &gtk::Widget, text: &str) -> Option<gtk::Label> {
    if let Some(label) = root.downcast_ref::<gtk::Label>()
        && label.label() == text
    {
        return Some(label.clone());
    }
    let mut child = root.first_child();
    while let Some(widget) = child {
        if let Some(found) = find_label(&widget, text) {
            return Some(found);
        }
        child = widget.next_sibling();
    }
    None
}

/// Lists only the keys that work today.
fn shortcuts_dialog() -> adw::ShortcutsDialog {
    let panels = adw::ShortcutsSection::new(Some("Panels"));
    panels.add(adw::ShortcutsItem::new("Switch to the other panel", "Tab"));
    panels.add(adw::ShortcutsItem::new("Step to the panel or favourites beside", "Left Right"));
    panels.add(adw::ShortcutsItem::new(dialogs::SHORTCUT_ONE_PANEL, "<Control>1"));
    panels.add(adw::ShortcutsItem::new(dialogs::SHORTCUT_TWO_PANELS, "<Control>2"));
    panels.add(adw::ShortcutsItem::new("Move the cursor", "Up Down"));
    panels.add(adw::ShortcutsItem::new("Open folder or file", "Return"));
    panels.add(adw::ShortcutsItem::new("Go to the parent folder", "BackSpace"));
    panels.add(adw::ShortcutsItem::new("Go back while a slow folder is loading", "Escape BackSpace"));
    panels.add(adw::ShortcutsItem::new("Type a path to go to", "<Control>l"));
    panels.add(adw::ShortcutsItem::new("Show hidden files", "<Control>h"));
    panels.add(adw::ShortcutsItem::new("Reload the folder", "<Control>r"));
    panels.add(adw::ShortcutsItem::new("Try again when a server can’t be reached", "Return <Control>r"));
    panels.add(adw::ShortcutsItem::new("Go back when a server can’t be reached", "Escape BackSpace"));

    let clipboard = adw::ShortcutsSection::new(Some("Clipboard and Menu"));
    clipboard.add(adw::ShortcutsItem::new("Cut the files", "<Control>x"));
    clipboard.add(adw::ShortcutsItem::new("Copy the files", "<Control>c"));
    clipboard.add(adw::ShortcutsItem::new("Paste into this folder", "<Control>v"));
    clipboard.add(adw::ShortcutsItem::new(
        "Copy the path of the files (on “..”, of this folder)",
        "<Control><Shift>c",
    ));
    clipboard.add(adw::ShortcutsItem::new("Open the menu for the file under the cursor", "Menu <Shift>F10"));

    let favourites = adw::ShortcutsSection::new(Some("Favourites"));
    favourites.add(adw::ShortcutsItem::new("Show or hide the favourites", "F1"));
    favourites.add(adw::ShortcutsItem::new("Add the current folder to the favourites", "<Control>d"));
    favourites.add(adw::ShortcutsItem::new("Move through the favourites", "Up Down"));
    favourites.add(adw::ShortcutsItem::new("Go there in the active panel", "Return"));
    favourites.add(adw::ShortcutsItem::new("Back to the panel", "Escape Tab"));
    favourites.add(adw::ShortcutsItem::new("Remove the favourite", "Delete"));
    favourites.add(adw::ShortcutsItem::new("Show the quick folder’s latest files", "F9"));
    favourites.add(adw::ShortcutsItem::new("Open the file picked there", "Return"));
    favourites.add(adw::ShortcutsItem::new("Copy or move it to the active panel’s folder", "F5 F6"));
    favourites.add(adw::ShortcutsItem::new("Rename, preview or edit it", "F2 F3 F4"));
    favourites.add(adw::ShortcutsItem::new("Move it to the trash", "Delete"));
    favourites.add(adw::ShortcutsItem::new("Its menu, as in a panel", "Menu <Shift>F10"));

    let search = adw::ShortcutsSection::new(Some("Jump to Name"));
    search.add(adw::ShortcutsItem::new("Start by typing any letter", "a...z"));
    search.add(adw::ShortcutsItem::new("Previous or next match", "Up Down"));
    search.add(adw::ShortcutsItem::new("Open and close the search", "Return"));
    search.add(adw::ShortcutsItem::new("Close the search", "Escape"));

    let marking = adw::ShortcutsSection::new(Some("Marking Files"));
    marking.add(adw::ShortcutsItem::new("Mark or unmark, then move down", "space Insert"));
    marking.add(adw::ShortcutsItem::new("Mark all files", "<Control>a"));
    marking.add(adw::ShortcutsItem::new("Unmark all files", "<Control><Shift>a"));
    marking.add(adw::ShortcutsItem::new(
        "Hold while clicking a file to mark or unmark it",
        "<Control>",
    ));
    marking.add(adw::ShortcutsItem::new(
        "Hold while clicking to mark from the cursor to that file",
        "<Shift>",
    ));

    let files = adw::ShortcutsSection::new(Some("Files"));
    files.add(adw::ShortcutsItem::new("Rename the file under the cursor", "F2"));
    files.add(adw::ShortcutsItem::new("Preview the file under the cursor", "F3"));
    files.add(adw::ShortcutsItem::new("Close the preview", "F3 Escape"));
    files.add(adw::ShortcutsItem::new("Pause or play the previewed video or sound", "<Control>space"));
    files.add(adw::ShortcutsItem::new("Edit in the text editor", "F4"));
    files.add(adw::ShortcutsItem::new("Copy to the other panel", "F5"));
    files.add(adw::ShortcutsItem::new("Move to the other panel", "F6"));
    files.add(adw::ShortcutsItem::new("New folder", "F7"));
    files.add(adw::ShortcutsItem::new("Move to the trash", "F8 Delete"));
    files.add(adw::ShortcutsItem::new("Delete permanently", "<Shift>F8 <Shift>Delete"));
    files.add(adw::ShortcutsItem::new("Open a terminal here", "<Shift>F4"));
    files.add(adw::ShortcutsItem::new("Show copy and move operations", "<Control>j"));
    files.add(adw::ShortcutsItem::new(
        "Hold while dropping to copy, or to move",
        "<Control> <Shift>",
    ));

    let general = adw::ShortcutsSection::new(Some("General"));
    general.add(adw::ShortcutsItem::new("Preferences", "<Control>comma"));
    general.add(adw::ShortcutsItem::new("Keyboard shortcuts", "<Control>question"));

    let dialog = adw::ShortcutsDialog::new();
    dialog.add(panels);
    dialog.add(favourites);
    dialog.add(search);
    dialog.add(marking);
    dialog.add(files);
    dialog.add(clipboard);
    dialog.add(general);
    dialog
}
