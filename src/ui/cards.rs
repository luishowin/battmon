//! Small stat cards used in the summary grid.

use adw::prelude::*;
use gtk::pango;

/// A title / big value / subtitle card.
#[derive(Clone)]
pub struct StatCard {
    pub root: gtk::Box,
    pub title: gtk::Label,
    pub value: gtk::Label,
    pub subtitle: gtk::Label,
}

/// Build a card. The title, value and subtitle can all be updated live.
pub fn stat_card(title: &str) -> StatCard {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 4);
    root.add_css_class("card");
    root.add_css_class("stat-card");
    root.set_size_request(200, -1);
    root.set_hexpand(true);

    let title_label = gtk::Label::new(Some(title));
    title_label.set_xalign(0.0);
    title_label.add_css_class("caption");
    title_label.add_css_class("dim-label");
    title_label.set_ellipsize(pango::EllipsizeMode::End);

    let value = gtk::Label::new(None);
    value.set_xalign(0.0);
    value.add_css_class("stat-value");

    let subtitle = gtk::Label::new(None);
    subtitle.set_xalign(0.0);
    subtitle.add_css_class("caption");
    subtitle.add_css_class("dim-label");
    subtitle.set_ellipsize(pango::EllipsizeMode::End);

    root.append(&title_label);
    root.append(&value);
    root.append(&subtitle);

    StatCard {
        root,
        title: title_label,
        value,
        subtitle,
    }
}

/// Colour of a card's numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    /// Theme success colour (green).
    Success,
    /// Theme warning colour (yellow).
    Warning,
}

impl StatCard {
    pub fn set(&self, value: &str, subtitle: &str) {
        self.value.set_text(value);
        self.subtitle.set_text(subtitle);
        self.subtitle.set_visible(!subtitle.is_empty());
    }

    pub fn set_title(&self, title: &str) {
        self.title.set_text(title);
    }

    /// Tint the card's numbers with a theme colour.
    pub fn set_tone(&self, tone: Tone) {
        for label in [&self.value, &self.subtitle] {
            label.remove_css_class("success");
            label.remove_css_class("warning");
            match tone {
                Tone::Plain => {}
                Tone::Success => label.add_css_class("success"),
                Tone::Warning => label.add_css_class("warning"),
            }
        }
    }
}
