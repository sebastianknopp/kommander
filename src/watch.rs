// Watching the shown folder for what GTK's listing misses or handles
// poorly, after GNOME Files (nautilus-monitor.c).
// SPDX-License-Identifier: GPL-3.0-or-later
//
// GTK's GtkDirectoryList watches a folder's contents, but:
// - it ignores a file being written to the end, so a download or a copy
//   keeps the size it had when it appeared (GNOME Files reads the file again
//   when the writer closes it: CHANGES_DONE_HINT);
// - a new file whose details can't be read at that moment is dropped;
// - a file renamed by another program comes out as gone + new, so the
//   cursor and marks on it are lost;
// - nothing happens when the folder itself is deleted, moved or replaced
//   (GNOME Files then goes to the nearest folder that still exists).
// A `FolderWatch` listens beside GTK's watcher, on the folder and on the
// folder holding it, and tells the panel (`Change`); what to do about it is
// the panel's business. Local folders only: shares send no change notices.

use std::path::PathBuf;

use gtk::prelude::*;
use gtk::gio;

/// What happened that the panel should act on.
#[derive(Debug, PartialEq)]
pub enum Change {
    /// A file here was written and closed: its size may have changed.
    Written(PathBuf),
    /// A file appeared here (made, or moved in).
    Appeared(PathBuf),
    /// A file here was renamed.
    Renamed { from: PathBuf, to: PathBuf },
    /// The folder itself was renamed or moved to `0`.
    FolderMoved(gio::File),
    /// The folder itself was deleted, or replaced by another one.
    FolderChanged,
}

/// Watches one folder (and its place in its parent) while it is shown.
pub struct FolderWatch {
    folder: gio::File,
    monitors: Vec<gio::FileMonitor>,
}

impl FolderWatch {
    /// Starts watching `folder`, calling `on` with each `Change`. None if
    /// it can't be watched at all.
    pub fn new(folder: &gio::File, on: impl Fn(Change) + 'static) -> Option<Self> {
        let on = std::rc::Rc::new(on);
        let mut monitors = Vec::new();
        if let Ok(monitor) = folder.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE) {
            let (folder, on) = (folder.clone(), on.clone());
            monitor.connect_changed(move |_, file, other, event| {
                if let Some(change) = inside(&folder, file, other, event) {
                    on(change);
                }
            });
            monitors.push(monitor);
        }
        if let Some(parent) = folder.parent()
            && let Ok(monitor) = parent.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        {
            let (folder, on) = (folder.clone(), on.clone());
            monitor.connect_changed(move |_, file, other, event| {
                if let Some(change) = in_parent(&folder, file, other, event) {
                    on(change);
                }
            });
            monitors.push(monitor);
        }
        (!monitors.is_empty()).then(|| FolderWatch { folder: folder.clone(), monitors })
    }

    pub fn folder(&self) -> &gio::File {
        &self.folder
    }
}

impl Drop for FolderWatch {
    fn drop(&mut self) {
        for monitor in &self.monitors {
            monitor.cancel();
        }
    }
}

/// What an event from the folder's own watcher means (`file` the file it
/// is about, `other` the other end of a move).
pub fn inside(
    folder: &gio::File,
    file: &gio::File,
    other: Option<&gio::File>,
    event: gio::FileMonitorEvent,
) -> Option<Change> {
    use gio::FileMonitorEvent as E;
    // About the folder itself (it was deleted, or moved away).
    if file.equal(folder) {
        return match (event, other) {
            (E::Renamed | E::MovedOut, Some(to)) => Some(Change::FolderMoved(to.clone())),
            (E::Deleted | E::Renamed | E::MovedOut | E::Moved | E::Unmounted, _) => Some(Change::FolderChanged),
            _ => None,
        };
    }
    let name = file.basename()?;
    match event {
        E::ChangesDoneHint => Some(Change::Written(name)),
        E::Created | E::MovedIn => Some(Change::Appeared(name)),
        E::Renamed => {
            let to = other?;
            to.parent().is_some_and(|parent| parent.equal(folder)).then_some(())?;
            Some(Change::Renamed { from: name, to: to.basename()? })
        }
        _ => None,
    }
}

/// What an event from the watcher of the folder's parent means: only what
/// concerns the folder itself counts.
pub fn in_parent(
    folder: &gio::File,
    file: &gio::File,
    other: Option<&gio::File>,
    event: gio::FileMonitorEvent,
) -> Option<Change> {
    use gio::FileMonitorEvent as E;
    if file.equal(folder) {
        return match (event, other) {
            (E::Renamed | E::MovedOut, Some(to)) => Some(Change::FolderMoved(to.clone())),
            // Gone; or something new under its name (made anew, moved in).
            (E::Deleted | E::MovedOut | E::Created | E::MovedIn, _) => Some(Change::FolderChanged),
            _ => None,
        };
    }
    // Another file renamed to the folder's name: it replaced the folder.
    if event == E::Renamed && other.is_some_and(|to| to.equal(folder)) {
        return Some(Change::FolderChanged);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use gio::FileMonitorEvent as E;

    fn f(path: &str) -> gio::File {
        gio::File::for_path(path)
    }

    #[test]
    fn events_inside_the_folder() {
        let folder = f("/data/work");
        assert_eq!(inside(&folder, &f("/data/work/a.mp4"), None, E::ChangesDoneHint), Some(Change::Written("a.mp4".into())));
        assert_eq!(inside(&folder, &f("/data/work/new.txt"), None, E::Created), Some(Change::Appeared("new.txt".into())));
        assert_eq!(
            inside(&folder, &f("/data/work/in.txt"), Some(&f("/elsewhere/in.txt")), E::MovedIn),
            Some(Change::Appeared("in.txt".into()))
        );
        assert_eq!(
            inside(&folder, &f("/data/work/old.txt"), Some(&f("/data/work/new.txt")), E::Renamed),
            Some(Change::Renamed { from: "old.txt".into(), to: "new.txt".into() })
        );
        // Growing, or gone: GTK's own watcher handles these.
        assert_eq!(inside(&folder, &f("/data/work/a.mp4"), None, E::Changed), None);
        assert_eq!(inside(&folder, &f("/data/work/a.mp4"), None, E::Deleted), None);
    }

    #[test]
    fn the_folder_itself_going() {
        let folder = f("/data/work");
        assert_eq!(inside(&folder, &folder, None, E::Deleted), Some(Change::FolderChanged));
        assert_eq!(inside(&folder, &folder, None, E::Changed), None);
        let parent_says = |file: &gio::File, other: Option<&gio::File>, event| in_parent(&folder, file, other, event);
        assert_eq!(parent_says(&folder, None, E::Deleted), Some(Change::FolderChanged));
        assert_eq!(parent_says(&folder, None, E::Created), Some(Change::FolderChanged));
        assert_eq!(parent_says(&folder, None, E::MovedOut), Some(Change::FolderChanged));
        match parent_says(&folder, Some(&f("/data/done")), E::Renamed) {
            Some(Change::FolderMoved(to)) => assert!(to.equal(&f("/data/done"))),
            other => panic!("{other:?}"),
        }
        assert_eq!(parent_says(&f("/data/other"), Some(&folder), E::Renamed), Some(Change::FolderChanged));
        // Its neighbours are none of its business.
        assert_eq!(parent_says(&f("/data/other"), None, E::Deleted), None);
        assert_eq!(parent_says(&f("/data/other"), None, E::ChangesDoneHint), None);
    }
}
