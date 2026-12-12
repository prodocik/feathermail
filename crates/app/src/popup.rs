//! Bounds for transient content, independent of the combined desktop size.

use gtk4::{self as gtk, prelude::*};

pub(crate) const MAX_CONTENT_WIDTH: i32 = 600;
pub(crate) const MAX_CONTENT_HEIGHT: i32 = 420;

pub(crate) fn label(text: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(48);
    label.set_single_line_mode(true);
    label
}

pub(crate) fn scroller(child: &impl IsA<gtk::Widget>) -> gtk::ScrolledWindow {
    let scroller = gtk::ScrolledWindow::new();
    scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
    scroller.set_propagate_natural_width(true);
    scroller.set_max_content_width(MAX_CONTENT_WIDTH);
    scroller.set_propagate_natural_height(true);
    scroller.set_max_content_height(MAX_CONTENT_HEIGHT);
    scroller.set_child(Some(child));
    scroller
}

pub(crate) fn suggestion_width(field: &gtk::Widget) -> i32 {
    let window_width = field
        .root()
        .and_then(|root| root.downcast::<gtk::Window>().ok())
        .map(|window| window.width());
    let monitor_width = field.native().and_then(|native| {
        let surface = native.surface()?;
        field
            .display()
            .monitor_at_surface(&surface)
            .map(|monitor| monitor.geometry().width())
    });
    bounded_width(field.width(), window_width, monitor_width)
}

pub(crate) fn align_left(popover: &gtk::Popover, field: &gtk::Widget, width: i32) {
    // GTK centres a popover on its pointing rectangle. Use the capped part
    // of a wide field so suggestions still start at the field's left edge.
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(
        0,
        0,
        width.min(field.width().max(1)),
        field.height().max(1),
    )));
}

fn bounded_width(field: i32, window: Option<i32>, monitor: Option<i32>) -> i32 {
    let available = [window, monitor]
        .into_iter()
        .flatten()
        .filter(|width| *width > 0)
        .map(|width| (width - 48).max(1))
        .fold(MAX_CONTENT_WIDTH, i32::min);
    field.max(320).min(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggestions_stay_compact_when_a_window_spans_two_monitors() {
        assert_eq!(bounded_width(4200, Some(5120), Some(2560)), 600);
        assert_eq!(bounded_width(512, Some(1440), Some(2560)), 512);
    }

    #[test]
    fn narrow_windows_and_monitors_override_the_suggestion_floor() {
        assert_eq!(bounded_width(240, Some(300), Some(1920)), 252);
        assert_eq!(bounded_width(240, Some(1920), Some(320)), 272);
        assert_eq!(bounded_width(0, None, None), 320);
        assert_eq!(bounded_width(100, Some(40), None), 1);
    }
}
