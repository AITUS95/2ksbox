//! What the platform's menu cannot do by itself on GTK, where the player's
//! menus are one popover on the header bar: a long list in it (the Disc
//! menu's) scrolls by itself, with the items under it in reach, and the
//! Clear Recent items leave the popover open. AppKit's and WinUI's menus
//! scroll on their own and close at every choice.
//!
//! mitsuami builds the menu again whenever its items change, in a new
//! popover, which closes the one on screen: `keep_open` opens the new one
//! at the same page. The rows are GTK's own private widgets, reached as
//! children by type name; a GTK that builds them another way gets the menu
//! as it is, whole and closing.

use launcher_core::shelf::MENU_ROWS;
use mitsuami::gtk::gtk::{self, gio};
use mitsuami::prelude::{sleep, spawn_local};
use gtk::prelude::*;
use std::cell::RefCell;
use std::time::Duration;

thread_local! {
    /// The page to open the next popover at (`keep_open`).
    static REOPEN: RefCell<Option<&'static str>> = const { RefCell::new(None) };
}

/// The header bar's menu button of the player's window.
fn button() -> Option<gtk::MenuButton> {
    fn find(widget: &gtk::Widget) -> Option<gtk::MenuButton> {
        match widget.downcast_ref::<gtk::MenuButton>() {
            Some(b) if b.is_primary() => Some(b.clone()),
            _ => children(widget).iter().find_map(find),
        }
    }
    gtk::Window::list_toplevels().iter().find_map(find)
}

fn children(widget: &gtk::Widget) -> Vec<gtk::Widget> {
    std::iter::successors(widget.first_child(), |w| w.next_sibling()).collect()
}

/// Once the window is up: every popover the menu gets, now and later.
pub fn install() {
    let Some(button) = button() else { return };
    dress(&button);
    button.connect_menu_model_notify(dress);
}

fn dress(button: &gtk::MenuButton) {
    let Some(popover) = button.popover() else { return };
    scroll_long(popover.upcast_ref());
    if let Some(model) = button.menu_model() {
        hold_open(popover.upcast_ref(), &model, &crate::CLEAR_ITEMS);
    }
    if let Some(page) = REOPEN.take() {
        button.popup();
        popover.set_property("visible-submenu", page);
    }
}

/// Put the rows of every section longer than `MENU_ROWS` in a scrolled
/// window that shows that many and a half, so the cut row says there are
/// more.
fn scroll_long(widget: &gtk::Widget) {
    let children = children(widget);
    children.iter().for_each(scroll_long);
    if widget.type_().name() != "GtkMenuSectionBox" {
        return;
    }
    let (Some(section), Some(rows)) = (widget.downcast_ref::<gtk::Box>(), children.last()) else { return };
    let items = self::children(rows);
    if items.len() <= MENU_ROWS || items.iter().any(|i| i.type_().name() != "GtkModelButton") {
        return;
    }
    let row = items[0].measure(gtk::Orientation::Vertical, -1).1;
    let scrolled = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .propagate_natural_width(true)
        .propagate_natural_height(true)
        .max_content_height(row * MENU_ROWS as i32 + row / 2)
        .build();
    section.remove(rows);
    scrolled.set_child(Some(rows));
    section.append(&scrolled);
}

/// A click on a row closes the popover before anything else hears of it,
/// so the `keep` rows take theirs first and activate their own action.
/// The keyboard's Enter still closes it, and `keep_open` opens it again.
fn hold_open(widget: &gtk::Widget, model: &gio::MenuModel, keep: &[&str]) {
    children(widget).iter().for_each(|c| hold_open(c, model, keep));
    if widget.type_().name() != "GtkModelButton" {
        return;
    }
    let Some(title) = widget.property::<Option<String>>("text").filter(|t| keep.contains(&t.as_str())) else { return };
    let Some(action) = action_of(model, &title) else { return };
    let click = gtk::GestureClick::builder().propagation_phase(gtk::PropagationPhase::Capture).build();
    click.connect_pressed(|click, _, _, _| _ = click.set_state(gtk::EventSequenceState::Claimed));
    click.connect_released(move |click, _, x, y| {
        if let Some(row) = click.widget().filter(|w| w.contains(x, y)) {
            let _ = row.activate_action(&action, None);
        }
    });
    widget.add_controller(click);
}

/// The action of the item titled `title`, in the menu or under it.
fn action_of(model: &gio::MenuModel, title: &str) -> Option<String> {
    let text = |i, name| model.item_attribute_value(i, name, None).and_then(|v| v.get::<String>());
    (0..model.n_items()).find_map(|i| match text(i, "label") {
        Some(label) if label == title => text(i, "action"),
        _ => ["section", "submenu"].iter().find_map(|link| action_of(&model.item_link(i, link)?, title)),
    })
}

/// The menu is about to change under the pointer: open it again at `page`,
/// the submenu it is on. Forgotten if it has not changed soon after.
pub fn keep_open(page: &'static str) {
    REOPEN.set(Some(page));
    spawn_local(async {
        sleep(Duration::from_secs(2)).await;
        REOPEN.take();
    });
}
