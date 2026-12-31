#![forbid(unsafe_code)]

use super::{Reader, Subscription, store};
use anyhow::{Context, Result, ensure};
use egui::{Button, Label, Modal, ScrollArea, TextEdit};

#[derive(Default)]
pub(super) struct Folder {
    pub(super) members: Vec<usize>,
    pub(super) collapsed: bool,
    pub(super) new_count: usize,
}

#[derive(Default)]
pub(super) struct FolderDialog {
    name: String,
    focused: bool,
    error: Option<String>,
}

pub(super) enum Change {
    Move(String),
    Rename(String),
    Ungroup,
}

impl<P> Reader<P> {
    pub(super) fn change_folder(&mut self, change: Change) -> Result<()> {
        ensure!(!self.busy, "Wait for the current operation to finish");
        let index = self.selected_feed.context("Select a subscription first")?;
        let current = &self.subscriptions[index].folder;
        let folders = &self.new_counts.folders;
        let members = match change {
            Change::Move(_) => std::slice::from_ref(&index),
            _ => {
                &folders
                    .get(current)
                    .context("Select a folder first")?
                    .members
            }
        };
        let name = match change {
            Change::Move(name) => name,
            Change::Rename(name) => {
                ensure!(
                    !name.is_empty() && !folders.contains_key(&name),
                    "Enter a new folder name"
                );
                name
            }
            Change::Ungroup => String::new(),
        };
        ensure!(name == store::folder_name(&name), "Invalid folder name");
        if current == &name {
            return Ok(());
        }

        // The group shares one previous name. Reuse each member's allocation
        // and restore the names if the atomic subscription write fails.
        let update = |feeds: &mut [Subscription], label: &str| {
            for &i in members {
                label.clone_into(&mut feeds[i].folder);
            }
        };
        let previous = std::mem::take(&mut self.subscriptions[index].folder);
        update(&mut self.subscriptions, &name);
        if let Err(error) = self.store.save_subscriptions(&self.subscriptions) {
            update(&mut self.subscriptions, &previous);
            return Err(error);
        }
        self.new_counts.regroup(&self.subscriptions);
        if let Some(folder) = self.new_counts.folders.get_mut(&name) {
            folder.collapsed = false;
        } else {
            self.collapsed[super::group_index(&self.subscriptions[index].url)] = false;
        }
        self.rebuild_rows();
        self.reveal_feed = true;
        self.ctx.request_repaint();
        Ok(())
    }

    pub(super) fn show_folders(&mut self) {
        let Some(mut dialog) = self.folder_dialog.take() else {
            return;
        };
        let Some(feed) = self.selected_feed.map(|i| &self.subscriptions[i]) else {
            return;
        };
        let folders = &self.new_counts.folders;
        let mut change = None;
        let modal = Modal::new(egui::Id::unique("feed-folder")).show(&self.ctx, |ui| {
            ui.set_width(310.0);
            ui.heading("Move subscription");
            let title = if feed.title.is_empty() {
                feed.url.as_str()
            } else {
                &feed.title
            };
            ui.add(Label::new(title).truncate())
                .on_hover_text(feed.url.as_str());
            if !feed.folder.is_empty() {
                ui.add(Label::new(format!("Current folder · {}", feed.folder)).truncate());
            }
            if !folders.is_empty() {
                ui.separator();
                if ui
                    .selectable_label(feed.folder.is_empty(), "No folder")
                    .clicked()
                {
                    change = Some(Change::Move(String::new()));
                }
                let height = ui.spacing().interact_size.y;
                ScrollArea::vertical().max_height(140.0).show_rows(
                    ui,
                    height,
                    folders.len(),
                    |ui, rows| {
                        for name in folders.keys().skip(rows.start).take(rows.len()) {
                            let button = Button::selectable(&feed.folder == name, name.as_str())
                                .wrap_mode(egui::TextWrapMode::Truncate)
                                .min_size(egui::vec2(ui.available_width(), height));
                            if ui.add(button).clicked() {
                                change = Some(Change::Move(name.clone()));
                            }
                        }
                    },
                );
            }
            ui.separator();
            let field = ui.add(
                TextEdit::singleline(&mut dialog.name)
                    .char_limit(store::MAX_FOLDER_CHARS)
                    .desired_width(f32::INFINITY)
                    .hint_text("New folder name"),
            );
            if !dialog.focused {
                field.request_focus();
                dialog.focused = true;
            }
            let submit = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let name = store::folder_name(&dialog.name);
            let existing = folders.contains_key(&name);
            let can_move = !name.is_empty() && name != feed.folder;
            ui.horizontal_wrapped(|ui| {
                let label = if existing {
                    "Move here"
                } else {
                    "Create and move"
                };
                if ui.add_enabled(can_move, Button::new(label)).clicked() || (can_move && submit) {
                    change = Some(Change::Move(name));
                } else if !feed.folder.is_empty()
                    && ui
                        .add_enabled(can_move && !existing, Button::new("Rename folder"))
                        .on_hover_text("Rename the current folder for all its subscriptions")
                        .clicked()
                {
                    change = Some(Change::Rename(name));
                }
            });
            if let Some(error) = &dialog.error {
                ui.label(error);
            }
            ui.horizontal(|ui| {
                if let Some(folder) = folders.get(&feed.folder)
                    && ui
                        .button(format!("Ungroup all ({})", folder.members.len()))
                        .on_hover_text("Remove this folder and keep all its subscriptions")
                        .clicked()
                {
                    change = Some(Change::Ungroup);
                }
                if ui.button("Cancel").clicked() {
                    ui.close();
                }
            });
        });
        if modal.should_close() {
            return;
        }
        if let Some(change) = change {
            match self.change_folder(change) {
                Ok(()) => return,
                Err(error) => dialog.error = Some(format!("{error:#}")),
            }
        }
        self.folder_dialog = Some(dialog);
    }
}
