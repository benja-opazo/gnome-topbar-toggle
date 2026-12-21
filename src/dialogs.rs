//! Non-blocking chooser dialogs (they never run a nested main loop, so tray
//! events and run updates keep flowing while they are open).

use gtk::gio;
use gtk::prelude::*;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub fn choose_script(current: Option<&Path>, on_pick: impl Fn(PathBuf) + 'static) {
    let dialog = gtk::FileChooserDialog::with_buttons(
        Some("Select Script"),
        None::<&gtk::Window>,
        gtk::FileChooserAction::Open,
        &[
            ("_Cancel", gtk::ResponseType::Cancel),
            ("_Open", gtk::ResponseType::Accept),
        ],
    );
    match current {
        Some(path) => {
            let _ = dialog.set_filename(path);
        }
        None => {
            if let Some(home) = dirs::home_dir() {
                dialog.set_current_folder(home);
            }
        }
    }
    dialog.connect_response(move |d, resp| {
        if resp == gtk::ResponseType::Accept
            && let Some(path) = d.filename()
        {
            on_pick(path);
        }
        // SAFETY: the dialog is not used after this point.
        unsafe { d.destroy() };
    });
    dialog.set_keep_above(true);
    dialog.show_all();
    dialog.present();
}

/// Lists installed applications (those that appear in the app grid) with a
/// search box. Calls `on_pick` with the desktop id, e.g. `firefox-esr.desktop`.
pub fn choose_app(on_pick: impl Fn(String) + 'static) {
    let dialog = gtk::Dialog::with_buttons(
        Some("Choose Application"),
        None::<&gtk::Window>,
        gtk::DialogFlags::empty(),
        &[
            ("_Cancel", gtk::ResponseType::Cancel),
            ("_Select", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_default_size(420, 560);
    dialog.set_default_response(gtk::ResponseType::Accept);

    let search = gtk::SearchEntry::new();
    search.set_margin(6);
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::Browse);
    let scroll = gtk::ScrolledWindow::new(None::<&gtk::Adjustment>, None::<&gtk::Adjustment>);
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.add(&list);

    let mut apps: Vec<gio::AppInfo> = gio::AppInfo::all()
        .into_iter()
        .filter(|a| a.should_show() && a.id().is_some())
        .collect();
    apps.sort_by_key(|a| a.display_name().to_lowercase());

    let mut rows = Vec::with_capacity(apps.len());
    for app in &apps {
        let Some(id) = app.id() else { continue };
        let row = gtk::ListBoxRow::new();
        let hbox = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        hbox.set_margin(4);
        let image = match app.icon() {
            Some(icon) => gtk::Image::from_gicon(&icon, gtk::IconSize::LargeToolbar),
            None => gtk::Image::from_icon_name(
                Some("application-x-executable"),
                gtk::IconSize::LargeToolbar,
            ),
        };
        let label = gtk::Label::new(Some(&app.display_name()));
        label.set_xalign(0.0);
        hbox.pack_start(&image, false, false, 0);
        hbox.pack_start(&label, true, true, 0);
        row.add(&hbox);
        row.set_widget_name(&id);
        if let Some(desc) = app.description() {
            row.set_tooltip_text(Some(&desc));
        }
        list.add(&row);
        let haystack = format!("{} {}", app.display_name(), id).to_lowercase();
        rows.push((row, haystack));
    }
    let rows = Rc::new(rows);

    let apply_filter = {
        let rows = Rc::clone(&rows);
        Rc::new(move |query: &str| {
            let q = query.trim().to_lowercase();
            for (row, hay) in rows.iter() {
                row.set_visible(q.is_empty() || hay.contains(&q));
            }
        })
    };
    {
        let apply_filter = Rc::clone(&apply_filter);
        search.connect_search_changed(move |s| apply_filter(&s.text()));
    }
    {
        let list = list.clone();
        let rows = Rc::clone(&rows);
        // Enter selects the first match. search-changed is delayed ~150 ms but
        // activate is not, so filter with the current text first.
        search.connect_activate(move |s| {
            apply_filter(&s.text());
            if let Some((row, _)) = rows.iter().find(|(r, _)| r.is_visible()) {
                list.select_row(Some(row));
                row.activate();
            }
        });
    }
    {
        let dialog = dialog.clone();
        list.connect_row_activated(move |_, _| dialog.response(gtk::ResponseType::Accept));
    }

    let content = dialog.content_area();
    content.pack_start(&search, false, false, 0);
    content.pack_start(&scroll, true, true, 0);

    dialog.connect_response(move |d, resp| {
        if resp == gtk::ResponseType::Accept
            // A selected row hidden by the search filter does not count.
            && let Some(row) = list.selected_row().filter(|r| r.is_visible())
        {
            on_pick(row.widget_name().to_string());
        }
        // SAFETY: the dialog is not used after this point.
        unsafe { d.destroy() };
    });
    dialog.set_keep_above(true);
    dialog.show_all();
    dialog.present();
    search.grab_focus();
}
