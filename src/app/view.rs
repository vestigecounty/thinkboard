//! Everything the app draws: the layered board scene, the in-place editor
//! overlay, the context menus, and the floating find bar / settings modal.
//!
//! The board itself is one `iced` canvas widget ([`Board`]); this module stacks
//! it between the backdrop dim and the GPU shadow layer, then pushes the
//! floating chrome on top.

use iced::widget::{
    Column, Row, Space, button, canvas as iced_canvas, column, container, mouse_area, row, shader,
    stack, text, text_editor, text_input,
};
use iced::{Element, Fill, Length, Padding, Point, Rectangle, Size, Theme};

use super::search::Search;
use super::{App, ContextMenuKind, Message, PICKER_REVEAL, chrome, command, settings, startup};
use crate::canvas::board::{self, Board};
use crate::canvas::hue_picker::HuePicker;
use crate::canvas::layered::layered;
use crate::canvas::{camera, md_edit, shadows};
use crate::document::IntoColor;
use crate::model;

use super::arrange::node_world_rect;

/// Node color swatches offered in the context menu: Obsidian's canonical
/// canvas presets `"1"`–`"6"` (red, orange, yellow, green, cyan, purple),
/// stored and rendered through `model::parse_color` so they round-trip
/// natively and stay consistent with the display swatch.
pub(super) const NODE_PALETTE: [&str; 6] = ["1", "2", "3", "4", "5", "6"];

/// How much larger the whole scene starts during the entrance (and grows
/// to during the exit): the classic Dashboard full-scene zoom.
const SCENE_ZOOM: f32 = 0.25;

/// Transparent, text-only styling for chrome buttons (the find bar's ‹ › ×),
/// using theme colors: `base` normally, `accent` (with a faint wash) on hover.
fn chrome_button_style(
    status: button::Status,
    base: iced::Color,
    accent: iced::Color,
) -> button::Style {
    button::Style {
        background: matches!(status, button::Status::Hovered | button::Status::Pressed)
            .then(|| iced::Background::Color(iced::Color { a: 0.14, ..accent })),
        text_color: match status {
            button::Status::Disabled => iced::Color { a: 0.35, ..base },
            button::Status::Hovered | button::Status::Pressed => accent,
            button::Status::Active => base,
        },
        border: iced::Border {
            radius: chrome::CONTROL_RADIUS.into(),
            ..Default::default()
        },
        ..button::Style::default()
    }
}

/// Chromeless editor: the rounded card drawn by the canvas shows through.
fn editor_style(_theme: &Theme, _status: text_editor::Status) -> text_editor::Style {
    text_editor::Style {
        background: iced::Color::TRANSPARENT.into(),
        border: iced::Border::default(),
        placeholder: iced::Color::from_rgba(1.0, 1.0, 1.0, 0.4),
        value: board::TEXT_COLOR,
        selection: iced::Color::from_rgba(0.35, 0.62, 1.0, 0.4),
    }
}

/// A color swatch in the node menu: a rounded, filled square whose border
/// brightens on hover.
fn swatch_style(color: iced::Color, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(color.into()),
        border: iced::Border {
            radius: chrome::SWATCH_RADIUS.into(),
            width: if hovered { 2.0 } else { 1.0 },
            color: if hovered {
                iced::Color::WHITE
            } else {
                iced::Color::from_rgba(1.0, 1.0, 1.0, 0.35)
            },
        },
        ..button::Style::default()
    }
}

/// The hue-picker (wheel) swatch: same rounded shape and hover border as a
/// color swatch, but filled with a smooth rainbow.
fn wheel_style(status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    let mut rainbow = iced::gradient::Linear::new(iced::Radians(std::f32::consts::FRAC_PI_2));
    for i in 0..=6 {
        rainbow = rainbow.add_stop(i as f32 / 6.0, model::hsv(i as f32 / 6.0, 1.0, 1.0).into_color());
    }
    button::Style {
        background: Some(iced::Background::Gradient(rainbow.into())),
        border: iced::Border {
            radius: chrome::SWATCH_RADIUS.into(),
            width: if hovered { 2.0 } else { 1.0 },
            color: if hovered {
                iced::Color::WHITE
            } else {
                iced::Color::from_rgba(1.0, 1.0, 1.0, 0.35)
            },
        },
        ..button::Style::default()
    }
}

/// A small square toggle chip (the auto-layout direction arrows): a subtle
/// filled button whose fill and border brighten on hover.
fn chip_style(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(
            iced::Color::from_rgba(1.0, 1.0, 1.0, if hovered { 0.16 } else { 0.06 }).into(),
        ),
        text_color: board::TEXT_COLOR,
        border: iced::Border {
            radius: 5.0.into(),
            width: 1.0,
            color: iced::Color::from_rgba(1.0, 1.0, 1.0, if hovered { 0.5 } else { 0.2 }),
        },
        ..button::Style::default()
    }
}

impl App {
    /// The camera used for drawing: during the overlay entrance/exit the
    /// whole scene scales around the viewport center — the Dashboard
    /// full-scene zoom. `screen = center + offset + world*zoom`, so scaling
    /// both `offset` and `zoom` scales the scene about the center.
    fn display_camera(&self) -> camera::Camera {
        let mut camera = self.camera;
        if self.overlay && self.reveal < 1.0 {
            let scale = 1.0 + SCENE_ZOOM * (1.0 - camera::ease_out_cubic(self.reveal));
            camera.zoom *= scale;
            camera.offset *= scale;
        }
        camera
    }

    /// The board as `camera` shows it — what `view` draws, and what the tour
    /// asks where a marker landed.
    pub(super) fn board(&self, camera: camera::Camera) -> Board<'_> {
        Board {
            nodes: &self.nodes,
            node_index: self
                .nodes
                .iter()
                .enumerate()
                .map(|(index, node)| (node.id.as_str(), index))
                .collect(),
            edges: &self.edges,
            // Links grouped by the port they leave, so the ones sharing a port
            // can share a trunk.
            ports: self.edges.iter().enumerate().fold(
                std::collections::HashMap::new(),
                |mut ports, (index, edge)| {
                    ports
                        .entry((edge.from_node.as_str(), edge.from_side.as_str()))
                        .or_insert_with(Vec::new)
                        .push(index);
                    ports
                },
            ),
            images: &self.images.handles,
            notes: &self.notes,
            embeds: &self.embeds.notes,
            hole: self.hole(),
            clusters: &self.clusters.list,
            cluster_links: &self.clusters.links,
            cluster_snapshots: &self.clusters.snapshots,
            config: &self.config,
            theme: &self.theme,
            camera,
            top_safe_inset: self.top_safe_inset,
            cache: &self.cache,
            editing: self.editing.as_ref().map(|editing| editing.index),
            overlay: self.overlay,
            // The settings modal and the two pickers all own input while open,
            // so board shortcuts/scroll don't fire underneath them.
            modal: self.settings_overlay
                || self.command_palette.is_some()
                || self.vault_browser.is_some()
                || self.note_picker.state.is_some()
                || self.theme_picker.is_some()
                || self.font_picker.is_some()
                || self.model_picker.is_some()
                || self.provider_picker.is_some(),
            switching: self.visits.strip.is_some(),
            context_menu: self.context_menu.is_some(),
            show_fps: self.show_fps,
            cells_flash: self.cells_shown(std::time::Instant::now()),
            spawning: &self.spawning,
            text_snapshots: &self.rasters.text,
            staging_snapshots: &self.rasters.staging,
            node_scroll: &self.node_scroll,
            reveal: self.reveal,
            selected: &self.selected,
            selected_edge: self.selected_edge,
            hovered_edge: self.hovered_edge,
            search: self.search.as_ref().map(|s| board::SearchView {
                query: &s.query,
                current_hit: s.matches.get(s.current).map(|current| {
                    let ordinal = s
                        .matches
                        .iter()
                        .filter(|m| m.node == current.node)
                        .position(|m| m.start == current.start)
                        .unwrap_or(0);
                    (current.node, ordinal)
                }),
                cards: &s.cards,
            }),
            ai_flows: &self.ai.flows,
            spent: &self.ai.spent,
            ghosts: &self.ghosts.cards,
            ghost_fade: self.ghost_fade(),
            ghost_fade_in: self.ghost_fade_in(),
            ghost_hovered: self.ghosts.hovered,
        }
    }

    pub(super) fn view(&self) -> Element<'_, Message> {
        let camera = self.display_camera();
        let content_alpha = if self.overlay {
            camera::ease_out_cubic(self.reveal).clamp(0.0, 1.0)
        } else {
            1.0
        };

        // Bottom layer: the dim (overlay) or the theme's background (windowed).
        // A fixed dark fill here left every theme's cards on the same neutral
        // grey — Solarized's teal on charcoal — whatever the theme said its
        // background was.
        let backdrop_color = if self.overlay {
            iced::Color {
                a: self.config.overlay_dim * content_alpha,
                ..iced::Color::BLACK
            }
        } else {
            self.theme.background
        };
        let backdrop = container(Space::new().width(Fill).height(Fill))
            .width(Fill)
            .height(Fill)
            .style(move |_| container::Style {
                background: Some(backdrop_color.into()),
                ..container::Style::default()
            });

        let shadow_layer = shader(shadows::ShadowLayer {
            instances: self.shadow_instances(camera, content_alpha),
        })
        .width(Fill)
        .height(Fill);

        // Layered rather than a plain canvas: its geometries have to stack, or
        // a card's fill can't cover the text of a card beneath it.
        let board = layered(self.board(camera));

        let mut layers = stack![backdrop, shadow_layer, board];
        // Under all of it, where the board draws the picture behind it itself
        // (`platform::PICTURE_IN_WINDOW`): filling the window at its own
        // proportions, as a desktop shows a wallpaper, and faded in with the
        // board, as macOS fades the window it's in there.
        if let Some(picture) = self.backdrop_in_window() {
            let picture = iced::widget::image(picture.clone())
                .width(Fill)
                .height(Fill)
                .content_fit(iced::ContentFit::Cover)
                .opacity(content_alpha);
            layers = stack![picture, layers];
        }

        if let Some(editor) = self.editor_overlay(camera) {
            layers = layers.push(editor);
        }
        if self.disk.missing && !self.scratch {
            layers = layers.push(self.missing_file_notice());
        } else if let Some(notice) = self.update_notice() {
            // A newer release, in a corner: the missing file's notice, which
            // can't wait, goes first.
            layers = layers.push(notice);
        }
        if let Some(menu) = self.context_menu_overlay() {
            layers = layers.push(menu);
        }
        if let Some(search) = &self.search {
            layers = layers.push(self.search_bar(search));
        }
        if let Some(palette) = &self.command_palette {
            layers = layers.push(command::view(self, palette));
        }
        if let Some(browser) = &self.vault_browser {
            layers = layers.push(self.vault_browser_view(browser));
        }
        if let Some(picker) = &self.note_picker.state {
            layers = layers.push(self.note_picker_view(picker));
        }
        if let Some(picker) = self.model_picker.as_ref().filter(|picker| !picker.over_settings) {
            layers = layers.push(self.model_picker_view(picker));
        }
        if let Some(picker) = self.font_picker.as_ref().filter(|picker| !picker.over_settings) {
            layers = layers.push(self.font_picker_view(picker));
        }
        if let Some(picker) = self.theme_picker.as_ref().filter(|picker| !picker.over_settings) {
            layers = layers.push(self.theme_picker_view(picker));
        }
        if let Some(picker) = self.provider_picker.as_ref().filter(|picker| !picker.over_settings) {
            layers = layers.push(self.provider_picker_view(picker));
        }
        if let Some(strip) = self.strip_view() {
            layers = layers.push(strip);
        }
        if self.settings_overlay {
            layers = layers.push(self.settings_overlay_view());
            // Chosen from the form, a picker belongs above it.
            if let Some(picker) = self.settings_picker() {
                layers = layers.push(picker);
            }
        }

        layers.into()
    }

    /// Analytic GPU shadows, drawn above the dim and below the cards. Node and
    /// cluster shadows crossfade together with their cards.
    fn shadow_instances(&self, camera: camera::Camera, content_alpha: f32) -> Vec<shadows::Instance> {
        let cluster_weight = if self.clusters.list.is_empty() {
            0.0
        } else {
            board::cluster_opacity(camera.zoom)
        };
        let mut instances: Vec<shadows::Instance> = Vec::new();

        if cluster_weight < 1.0 {
            let node_alpha = 0.6 * content_alpha * (1.0 - cluster_weight);
            // Frames get no shadow: they sit behind the cards they enclose, so
            // one would fall *across* their own contents.
            let cards = self.nodes.iter().enumerate().filter(|(_, node)| !node.is_group());
            // A card dimmed by the find bar casts a dimmed shadow, or the
            // shadow outlined it at full strength on the board around it.
            let matched: &[usize] = self.search.as_ref().map_or(&[], |search| &search.cards);
            instances.extend(cards.map(|(index, node)| {
                let mut rect = camera.rect_to_screen(node_world_rect(node));
                let mut alpha = node_alpha * board::search_dim(matched, index);
                // Track the spawn zoom-in of freshly created nodes.
                if let Some(started) = self.spawning.get(&index) {
                    let t = (started.elapsed().as_secs_f32()
                        / self.config.anim_secs(super::SPAWN_DURATION.as_secs_f32()))
                    .clamp(0.0, 1.0);
                    let scale = 0.2 + 0.8 * camera::ease_out_back(t);
                    let center = rect.center();
                    rect = Rectangle::new(
                        Point::new(
                            center.x - rect.width * scale / 2.0,
                            center.y - rect.height * scale / 2.0,
                        ),
                        Size::new(rect.width * scale, rect.height * scale),
                    );
                    alpha *= camera::ease_out_cubic(t);
                }
                shadows::Instance {
                    pos: [rect.x + 5.0 * camera.zoom, rect.y + 7.0 * camera.zoom],
                    size: [rect.width, rect.height],
                    corner_radius: 8.0 * camera.zoom,
                    blur: (22.0 * camera.zoom).max(0.5),
                    alpha,
                    _pad: 0.0,
                }
            }));
        }

        if cluster_weight > 0.0 {
            let cluster_alpha = 0.6 * content_alpha * cluster_weight;
            instances.extend(self.clusters.list.iter().map(|cluster| {
                let rect = camera.rect_to_screen(cluster.bounds);
                shadows::Instance {
                    pos: [rect.x + 5.0 * camera.zoom, rect.y + 7.0 * camera.zoom],
                    size: [rect.width, rect.height],
                    corner_radius: 12.0 * camera.zoom,
                    blur: (22.0 * camera.zoom).max(0.5),
                    alpha: cluster_alpha,
                    _pad: 0.0,
                }
            }));
        }
        instances
    }

    /// The in-place editor, positioned over the node being edited. Its box is
    /// computed by [`App::editor_box`], which deferred caret placement also
    /// reads — so the two never drift apart.
    fn editor_overlay(&self, camera: camera::Camera) -> Option<Element<'_, Message>> {
        let editing = self.editing.as_ref()?;
        let b = self.editor_box(editing.index)?;
        let zoom = camera.zoom;

        // The editor widget has no alignment API; the vendored iced_graphics
        // reads this to align its lines (center vs left) to match read mode.
        iced_graphics::text::editor::set_editor_centered(b.centered);

        let key_binding = match editing.target {
            super::edit::EditTarget::Body | super::edit::EditTarget::Note { .. } => editor_key_binding,
            super::edit::EditTarget::Label => caption_key_binding,
        };
        let editor = text_editor(&editing.content)
            .on_action(Message::EditorAction)
            .key_binding(key_binding)
            .font(md_edit::Palette::from_theme(&self.theme).base_font())
            .size(b.font_size * zoom)
            .line_height(iced::advanced::text::LineHeight::Relative(1.2))
            .padding(0)
            .width(b.width)
            .height(Length::Fixed(b.height))
            .style(editor_style)
            // Obsidian-style live styling: markers stay visible, content is
            // styled (bold/italic/code/links/headings) as you type.
            .highlight_with::<md_edit::MdHighlighter>(
                md_edit::Palette::from_theme(&self.theme),
                md_edit::to_format,
            );

        Some(
            container(editor)
                .width(Fill)
                .height(Fill)
                .padding(Padding {
                    top: b.origin.y,
                    left: b.origin.x,
                    right: 0.0,
                    bottom: 0.0,
                })
                .into(),
        )
    }

    /// The open right-click menu (canvas / node / link), clamped to stay
    /// on-screen, over a full-screen catcher that dismisses it.
    fn context_menu_overlay(&self) -> Option<Element<'_, Message>> {
        let menu = self.context_menu.as_ref()?;

        // Shared chrome styles (captured by Copy, so each `.style()` reuses
        // them) — the menu recolors with the theme like the palette does.
        let theme = self.theme;
        let item_style = move |_t: &Theme, s: button::Status| chrome::menu_item(&theme, s, false);
        let delete_style = move |_t: &Theme, s: button::Status| chrome::danger_item(&theme, s);
        let sep_style = move |_t: &Theme| chrome::separator(&theme);
        let sep = move || container(Space::new().width(Fill).height(1.0)).style(sep_style);

        // A menu row with a fixed leading "check column": toggle rows draw a
        // real, centered checkbox; plain rows reserve the same column so every
        // label lines up (rather than the old baseline ☑/☐ text glyphs, which
        // sat small on the baseline and left non-toggle rows un-indented).
        let (accent, muted, font) = (theme.accent, theme.text_muted, theme.ui_font());
        let item = move |check: Option<bool>, label: &'static str, msg: Message| -> Element<Message> {
            const BOX: f32 = 15.0;
            let gutter: Element<Message> = match check {
                Some(on) => {
                    // Black or white tick, whichever contrasts with the accent fill.
                    let lum = 0.299 * accent.r + 0.587 * accent.g + 0.114 * accent.b;
                    let tick = if lum > 0.6 { iced::Color::BLACK } else { iced::Color::WHITE };
                    let mark: Element<Message> = if on {
                        text("✓").size(11).font(font).color(tick).into()
                    } else {
                        Space::new().into()
                    };
                    container(mark)
                        .width(BOX)
                        .height(BOX)
                        .align_x(iced::alignment::Horizontal::Center)
                        .align_y(iced::alignment::Vertical::Center)
                        .style(move |_t: &Theme| container::Style {
                            // Off: a clearly-visible empty box (muted border +
                            // faint fill) so the row still reads as a toggle.
                            background: Some(if on {
                                accent.into()
                            } else {
                                iced::Color { a: 0.08, ..muted }.into()
                            }),
                            border: iced::Border {
                                radius: chrome::SWATCH_RADIUS.into(),
                                width: 1.0,
                                color: if on { accent } else { muted },
                            },
                            ..container::Style::default()
                        })
                        .into()
                }
                None => Space::new().width(BOX).height(BOX).into(),
            };
            button(
                row![gutter, text(label).size(14).font(font)]
                    .spacing(8)
                    .align_y(iced::alignment::Vertical::Center),
            )
            .width(Fill)
            .on_press(msg)
            .padding([6, 12])
            .style(item_style)
            .into()
        };

        let content: Element<Message> = match menu.kind {
            ContextMenuKind::Canvas { world } => {
                // In a vacant cell of the cluster grid, the card starts in its
                // middle.
                let mut items = column![item(None, "Add card", Message::CreateNode { world: self.topic_spot(world) })];
                // Zoomed out to the clusters, with the grid on, they can be
                // tidied from here, where they're being looked at: the
                // selected clusters, when there are, or else all of them —
                // never both offered, the selection being what's meant.
                // Gathered toward where the menu was asked for.
                if let Some(selected) = self.cluster_menu_rows() {
                    let (tidy, gather) = cluster_menu_words(selected);
                    let tidied = if selected { Message::TidySelectedTopics } else { Message::TidyTopics };
                    items = items
                        .push(item(None, tidy, tidied))
                        .push(item(None, gather, Message::GatherTopics { selected, at: Some(world) }));
                }
                items
                    .push(sep())
                    .push(item(Some(self.config.auto_layout), "Auto-layout", Message::ToggleAutoLayout))
                    .push(sep())
                    .push(item(Some(self.config.snap_to_grid), "Snap to grid", Message::ToggleSnap))
                    .push(sep())
                    .push(item(None, "Paste", Message::Paste { world }))
                    .width(Length::Fixed(self.board_menu_width()))
                    .spacing(4)
                    .into()
            }
            ContextMenuKind::Node => self.node_menu(item_style, delete_style, sep),
            ContextMenuKind::Link => self.link_menu(delete_style, sep),
        };

        let panel = container(content)
            .padding(4)
            .style(move |_t: &Theme| chrome::panel(&theme, theme.elevated()));
        // Keep the menu on-screen: shift it in from the right/bottom edges so a
        // click near a corner doesn't clip it.
        let size = self.context_menu_size();
        let viewport = self.camera.viewport;
        const EDGE: f32 = 8.0;
        let left = menu
            .screen
            .x
            .min((viewport.width - size.width - EDGE).max(0.0))
            .max(0.0);
        let top = menu
            .screen
            .y
            .min((viewport.height - size.height - EDGE).max(0.0))
            .max(0.0);

        // A full-screen catcher below the menu dismisses it on any click
        // outside the menu items.
        let catcher =
            mouse_area(Space::new().width(Fill).height(Fill)).on_press(Message::CloseContextMenu);
        Some(
            stack![
                catcher,
                container(panel).width(Fill).height(Fill).padding(Padding {
                    top,
                    left,
                    right: 0.0,
                    bottom: 0.0,
                })
            ]
            .into(),
        )
    }

    /// The swatch row both the node and the link menus lead with — presets,
    /// the last custom color, and the wheel that unrolls into a hue bar. A pick
    /// sends `SetNodeColor`, which colors whichever is selected.
    fn color_row(&self) -> Element<'_, Message> {
        // Swatch/wheel size and gap; the hue bar matches the swatch height so
        // expanding the picker doesn't change the row height.
        const SW: f32 = 24.0;
        const GAP: f32 = 6.0;
        let extra = self
            .extra_swatch
            .as_deref()
            .filter(|e| !NODE_PALETTE.contains(e));

        let body: Element<Message> = if self.color_picker_open {
            // A smooth hue bar, same height as the swatch row, that unrolls
            // from center when the picker opens.
            let reveal = match self.picker_anim {
                Some(start) => camera::ease_out_cubic(
                    (start.elapsed().as_secs_f32() / self.config.anim_secs(PICKER_REVEAL))
                        .clamp(0.0, 1.0),
                ),
                None => 1.0,
            };
            iced_canvas(HuePicker { reveal })
                .width(Fill)
                .height(Length::Fixed(SW))
                .into()
        } else {
            let mut colors: Vec<String> = NODE_PALETTE.iter().map(|s| (*s).to_owned()).collect();
            if let Some(extra) = extra {
                colors.push(extra.to_owned());
            }
            // Leading "default" swatch (the default card color) clears the
            // node's color.
            let default_color = self.theme.card_fill;
            let mut row = Row::new()
                .push(
                    button(Space::new().width(SW).height(SW))
                        .padding(0)
                        .on_press(Message::SetNodeColor(None))
                        .style(move |_theme, status| swatch_style(default_color, status)),
                )
                .spacing(GAP);
            for hex in colors {
                let color = model::parse_color(&hex)
                    .map(IntoColor::into_color)
                    .unwrap_or(iced::Color::WHITE);
                row = row.push(
                    button(Space::new().width(SW).height(SW))
                        .padding(0)
                        .on_press(Message::SetNodeColor(Some(hex)))
                        .style(move |_theme, status| swatch_style(color, status)),
                );
            }
            // The rainbow wheel that expands the hue picker.
            row = row.push(
                button(Space::new().width(SW).height(SW))
                    .padding(0)
                    .on_press(Message::ExpandColorPicker)
                    .style(|_theme, status| wheel_style(status)),
            );
            row.into()
        };
        body
    }

    /// The link menu: its color, its label, its arrows — and Delete.
    fn link_menu<'a>(
        &'a self,
        delete_style: impl Fn(&Theme, button::Status) -> button::Style + Copy + 'a,
        sep: impl Fn() -> container::Container<'a, Message> + Copy + 'a,
    ) -> Element<'a, Message> {
        use crate::model::EdgeEnd::{Arrow, None as Bare};
        let Some(edge) = self.selected_edge.and_then(|i| self.edges.get(i)) else {
            return Space::new().into();
        };
        let font = self.theme.ui_font();
        let accent = self.theme.accent;

        // Committed when the menu closes, Return included — see
        // `App::commit_link_label`.
        let draft = self.link_label_draft.as_ref().map_or("", |(_, draft)| draft.as_str());
        let label = text_input("Label", draft)
            .on_input(Message::LinkLabelInput)
            .on_submit(Message::CloseContextMenu)
            .size(14)
            .font(font)
            .padding([6, 10]);

        let current = (edge.from_end(), edge.to_end());
        let chip = move |glyph: &'static str, from, to| {
            let on = current == (from, to);
            button(text(glyph).size(14).font(font).width(Fill).center())
                .width(Length::Fixed(40.0))
                .padding([6, 0])
                .on_press(Message::SetLinkEnds { from, to })
                .style(move |theme: &Theme, status| {
                    let mut style = chip_style(theme, status);
                    if on {
                        style.background = Some(iced::Color { a: 0.35, ..accent }.into());
                        style.border.color = accent;
                    }
                    style
                })
        };
        let arrows = row![
            text("Arrows").size(14).font(font).width(Fill),
            chip("—", Bare, Bare),
            chip("→", Bare, Arrow),
            chip("↔", Arrow, Arrow),
        ]
        .spacing(6)
        .align_y(iced::alignment::Vertical::Center)
        .padding([0, 12]);

        let delete = button(text("Delete link").size(14))
            .width(Fill)
            .on_press(Message::DeleteSelected)
            .padding([6, 12])
            .style(delete_style);

        column![
            container(self.color_row()).padding([6, 12]).width(Fill),
            sep(),
            container(label).padding([0, 8]),
            sep(),
            arrows,
            sep(),
            delete,
        ]
        .width(Length::Fixed(self.node_menu_width()))
        .spacing(4)
        .into()
    }

    /// The node menu's body: the color swatch row (or the expanded hue picker),
    /// then Ask AI, auto-layout and Delete.
    fn node_menu<'a>(
        &'a self,
        item_style: impl Fn(&Theme, button::Status) -> button::Style + Copy + 'a,
        delete_style: impl Fn(&Theme, button::Status) -> button::Style + Copy + 'a,
        sep: impl Fn() -> container::Container<'a, Message> + Copy + 'a,
    ) -> Element<'a, Message> {
        let delete_label = if self.selected.len() > 1 {
            format!("Delete {} cards", self.selected.len())
        } else {
            "Delete".to_owned()
        };
        let delete = button(text(delete_label).size(14))
            .width(Fill)
            .on_press(Message::DeleteSelected)
            .padding([6, 12])
            .style(delete_style);

        // Fixed menu width — presets + optional extra + wheel — so expanding
        // the picker never resizes the menu.
        let menu_width = self.node_menu_width();
        let mut items: Vec<Element<Message>> =
            vec![container(self.color_row()).padding([6, 12]).width(Fill).into()];
        // "Ask AI" only when an AI endpoint is configured (not "Off"), saying
        // what the question goes to: a free model, whose provider may train
        // on it, is worth knowing as it's asked.
        if self.config.ai_enabled() {
            items.push(sep().into());
            let target = text(self.ask_ai_menu_words()).size(12).color(self.theme.text_muted).wrapping(iced::widget::text::Wrapping::None);
            items.push(
                button(
                    row![text("Ask AI").size(14), Space::new().width(Fill), target]
                        .spacing(8)
                        .align_y(iced::alignment::Vertical::Center),
                )
                    .width(Fill)
                    .on_press(Message::AskAi)
                    .padding([6, 12])
                    .style(item_style)
                    .into(),
            );
        }
        // Grouping, like auto-layout below it, only means anything for more
        // than one node — and a frame can't be wrapped in another frame here.
        if self.groupable_selection() {
            items.push(sep().into());
            items.push(
                button(text("Group").size(14))
                    .width(Fill)
                    .on_press(Message::GroupSelection)
                    .padding([6, 12])
                    .style(item_style)
                    .into(),
            );
        }
        // An image card can be what's behind the overlay.
        if self.selected_image_file().is_some() {
            items.push(sep().into());
            items.push(
                button(text("Use as overlay background").size(14))
                    .width(Fill)
                    .on_press(Message::UseAsOverlayBackground)
                    .padding([6, 12])
                    .style(item_style)
                    .into(),
            );
        }
        items.push(sep().into());
        // "Distribute" (Mermaid-style auto-layout) only applies to more than
        // one node.
        if self.selected.len() > 1 {
            // "Auto-layout →" runs the default left-to-right layout; the small
            // ↓ chip runs top-down.
            let main = button(text("Auto-layout \u{2192}").size(14))
                .width(Fill)
                .on_press(Message::AutoLayout(crate::document::layout::Direction::Right))
                .padding([6, 12])
                .style(item_style);
            let down = button(text("\u{2193}").size(14).width(Fill).center())
                .width(Length::Fixed(32.0))
                .padding([6, 0])
                .on_press(Message::AutoLayout(crate::document::layout::Direction::Down))
                .style(chip_style);
            let layout_row = Row::new()
                .push(main)
                .push(down)
                .spacing(6)
                .align_y(iced::alignment::Vertical::Center)
                .width(Fill)
                .padding(Padding {
                    top: 0.0,
                    right: 12.0,
                    bottom: 0.0,
                    left: 0.0,
                });
            items.push(layout_row.into());
            items.push(sep().into());
        }
        items.push(delete.into());

        Column::with_children(items)
            .width(Length::Fixed(menu_width))
            .spacing(4)
            .into()
    }

    /// The settings form as an in-board modal: a dim backdrop (click to close)
    /// behind a centered panel of the form's natural height, capped by the
    /// window. Opened from the command palette; the tray still uses the
    /// settings window.
    fn settings_overlay_view(&self) -> Element<'_, Message> {
        let ct = self.theme;
        let viewport = self.camera.viewport;
        // Narrower than a window that's narrower than the panel: the form
        // stacks its rows rather than run off the edge.
        let width = (viewport.width - 32.0).clamp(240.0, 600.0);
        let height = (viewport.height - 32.0).clamp(200.0, 720.0);

        // Render the form under the settings window's own theme, so its
        // pick lists' menus match the standalone Settings window exactly (the
        // board window is `Theme::Dark`, which would recolor them).
        let form = iced::widget::themer(Some(startup::settings_theme(self)), settings::modal(self, width));

        let panel = container(form)
            .width(Length::Fixed(width))
            .max_height(height)
            .clip(true)
            .style(move |_theme| chrome::panel(&ct, ct.background));

        // A click on the panel is swallowed; a click on the backdrop closes.
        let panel = mouse_area(panel).on_press(Message::Noop);

        // Hung from where a full-height panel's top would be, rather than
        // centred: each tab is its own height, and centred, the tabs jumped
        // up and down under the pointer as you went along them.
        let top = ((viewport.height - height) / 2.0).max(16.0);
        let backdrop = mouse_area(
            container(panel)
                // What a picker opened from the form is kept inside.
                .id(super::picker::FORM_HOST.clone())
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .padding(iced::Padding { top, ..iced::Padding::ZERO })
                .style(|_theme| container::Style {
                    background: Some(iced::Color { a: 0.45, ..iced::Color::BLACK }.into()),
                    ..container::Style::default()
                }),
        )
        .on_press(Message::CloseSettingsOverlay);

        backdrop.into()
    }

    /// The floating find bar: one compact field, top centre — a magnifier, the
    /// query typed straight into the bar, the count inside it, then ‹ › ×.
    /// It used to be a panel holding a boxed input, a count beside it and the
    /// buttons spread out after that; the bar now *is* the field, its accent
    /// edge saying it has the keyboard.
    fn search_bar(&self, search: &Search) -> Element<'_, Message> {
        // Styled from the Obsidian ColorTheme so the bar recolors with the theme
        // (the overlay window itself stays on Theme::Dark).
        let theme = &self.theme;
        let font = theme.ui_font();
        let ct = self.theme;
        let (text_c, muted, accent) = (theme.text, theme.text_muted, theme.accent);

        let count = if search.matches.is_empty() {
            if search.query.is_empty() { String::new() } else { "No results".to_owned() }
        } else {
            format!("{} of {}", search.current + 1, search.matches.len())
        };

        // Square, and quiet until hovered: three of them would otherwise
        // outweigh the query they act on.
        let step = move |label: &'static str, size: f32, message: Option<Message>| {
            button(
                container(text(label).size(size).font(font))
                    .width(Length::Fixed(26.0))
                    .height(Length::Fixed(26.0))
                    .center_x(Length::Fixed(26.0))
                    .center_y(Length::Fixed(26.0)),
            )
            .padding(0)
            .on_press_maybe(message)
            .style(move |_theme, status| chrome_button_style(status, muted, accent))
        };
        let can_step = !search.matches.is_empty();

        let input = text_input("Find on board…", &search.query)
            .id(super::SEARCH_INPUT.clone())
            .on_input(Message::SearchInput)
            .size(14)
            .font(font)
            .padding([0, 4])
            .width(Fill)
            .style(move |_theme, _status| iced::widget::text_input::Style {
                // No box of its own: the bar is the field.
                background: iced::Background::Color(iced::Color::TRANSPARENT),
                border: iced::Border::default(),
                icon: muted,
                placeholder: muted,
                value: text_c,
                selection: iced::Color { a: 0.30, ..accent },
            });

        let divider = container(Space::new().width(1).height(18))
            .style(move |_theme| container::Style {
                background: Some(iced::Color { a: 0.12, ..text_c }.into()),
                ..container::Style::default()
            });

        let bar = row![
            iced::widget::canvas(chrome::Icon { glyph: chrome::Glyph::Magnifier, color: muted }).width(14).height(14),
            input,
            text(count).size(12).font(font).color(muted).wrapping(iced::widget::text::Wrapping::None),
            divider,
            row![
                step("‹", 16.0, can_step.then_some(Message::SearchPrev)),
                step("›", 16.0, can_step.then_some(Message::SearchNext)),
                step("✕", 12.0, Some(Message::CloseSearch)),
            ]
            .spacing(2),
        ]
        .spacing(6)
        .align_y(iced::Alignment::Center);

        // As wide as the design asks, or the window less a margin each side.
        let width = (self.camera.viewport.width - 32.0).clamp(160.0, 360.0);
        let panel = container(bar)
            .width(Length::Fixed(width))
            .height(Length::Fixed(38.0))
            .padding(Padding { top: 0.0, right: 6.0, bottom: 0.0, left: 12.0 })
            .center_y(Length::Fixed(38.0))
            .style(move |_theme| chrome::accent_panel(&ct));

        container(panel)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Top)
            // Extra top inset so the centered bar clears the MacBook notch.
            .padding(Padding {
                top: 44.0,
                right: 16.0,
                bottom: 0.0,
                left: 16.0,
            })
            .into()
    }

    /// Says, along the bottom of the board, that its file was moved or deleted
    /// and nothing is being saved — with the way to write it again. The board
    /// in front of you may be the only copy left, so it's said where it can't
    /// be missed rather than in a log.
    fn missing_file_notice(&self) -> Element<'_, Message> {
        let ct = self.theme;
        let font = ct.ui_font();
        let name = self
            .canvas_path
            .file_name()
            .map_or_else(|| "This board's file".to_owned(), |name| name.to_string_lossy().into_owned());
        let notice = row![
            text(format!("{name} was moved or deleted, so changes here aren't being saved."))
                .size(14)
                .font(font)
                .color(ct.text),
            button(text("Save it again").size(14).font(font))
                .padding([4, 10])
                .on_press(Message::RestoreFile)
                .style(move |_theme, status| {
                    let mut style = chrome_button_style(status, ct.accent, ct.accent);
                    style.border = iced::Border { width: 1.0, color: ct.accent, ..style.border };
                    style
                }),
        ]
        .spacing(14)
        .align_y(iced::Alignment::Center);
        let panel =
            container(notice).padding([10, 14]).style(move |_theme| chrome::panel(&ct, ct.elevated()));
        container(panel)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Bottom)
            .padding(Padding { top: 0.0, right: 16.0, bottom: 28.0, left: 16.0 })
            .into()
    }

    /// What the card menu says beside Ask AI: the label, fitted to the row —
    /// its padding, "Ask AI" and the gaps either side of the space between
    /// taken off — so a long model name is cut, and not whether it's free.
    pub(super) fn ask_ai_menu_words(&self) -> String {
        let label = self.ask_ai_label();
        let room = self.node_menu_width() - 24.0 - chrome::ui_width("Ask AI", 14.0, &self.theme) - 2.0 * 8.0;
        chrome::fit_line(&label.what, label.after(), 12.0, room, &self.theme)
    }

    /// Width of the node context menu: the swatch row (default + presets +
    /// optional extra + wheel) plus side padding, so opening the color picker
    /// never resizes it. Shared by `node_menu` and `context_menu_size`.
    pub(super) fn node_menu_width(&self) -> f32 {
        const SW: f32 = 24.0;
        const GAP: f32 = 6.0;
        let has_extra = self
            .extra_swatch
            .as_deref()
            .is_some_and(|e| !NODE_PALETTE.contains(&e));
        let count = NODE_PALETTE.len() + has_extra as usize + 2;
        count as f32 * SW + (count - 1) as f32 * GAP + 24.0
    }

    /// Whether the board's menu offers the cluster grid's rows — at the
    /// cluster view, with the grid on — and if so, whether they're the
    /// selected clusters' rather than all of them: only with a cluster
    /// selected, not a card of one. One place, as the menu, its size and a
    /// recording of it all ask.
    pub(super) fn cluster_menu_rows(&self) -> Option<bool> {
        (self.config.cluster_grid && !self.clusters.list.is_empty() && self.camera.zoom < self.config.cluster_zoom)
            .then(|| self.cluster_chosen())
    }

    /// Width of the board's menu: 200, or wider for a row that wouldn't fit
    /// on one line — measured in the theme's face, which may be wider than
    /// the system's, past its box's column and the gap after it, the row's
    /// padding, and a pixel either side for iced's shaping, which places a
    /// glyph a hair from ours. Shared by the menu and `context_menu_size`.
    pub(super) fn board_menu_width(&self) -> f32 {
        let clusters = self.cluster_menu_rows().map(cluster_menu_words);
        let widest = ["Add card", "Auto-layout", "Snap to grid", "Paste"]
            .into_iter()
            .chain(clusters.into_iter().flat_map(|(tidy, gather)| [tidy, gather]))
            .map(|label| chrome::ui_width(label, 14.0, &self.theme))
            .fold(0.0, f32::max);
        (widest + 15.0 + 8.0 + 24.0 + 2.0).ceil().max(200.0)
    }

    /// Approximate on-screen size of the open context menu, used only to keep
    /// it from opening off a window edge. Heights are estimated from the row
    /// count (exactness isn't needed — it just bounds the clamp).
    fn context_menu_size(&self) -> Size {
        const ROW: f32 = 30.0; // a text button with [6,12] padding
        const RULE: f32 = 1.0; // a separator's own height
        const GAP: f32 = 4.0; // the column's spacing — between *every* two children
        const PAD: f32 = 8.0; // the panel's 4px padding on both sides
        // A column of `rows` items and `rules` separators under a `first` child
        // of its own height. The spacing used to be counted once per separator,
        // as if it only sat beside rules; it sits between every pair, which left
        // the estimate 16px short and the bottom item clipped near the edge.
        let column = |first: Option<f32>, rows: usize, rules: usize| {
            let children = rows + rules + usize::from(first.is_some());
            first.unwrap_or(0.0)
                + rows as f32 * ROW
                + rules as f32 * RULE
                + children.saturating_sub(1) as f32 * GAP
        };
        let Some(menu) = &self.context_menu else {
            return Size::ZERO;
        };
        let (width, height) = match menu.kind {
            // Add card, two toggles, Paste, a rule between each — and the
            // cluster grid's two under Add card when it offers them.
            ContextMenuKind::Canvas { .. } => {
                let clusters = if self.cluster_menu_rows().is_some() { 2 } else { 0 };
                (self.board_menu_width(), column(None, 5 + clusters, 4))
            }
            ContextMenuKind::Node => {
                // Counted off the same conditions `node_menu` builds from:
                // under the colour row (24px swatches + [6,12] padding), Ask AI,
                // Group and the overlay background each bring the rule above
                // them, a rule always precedes Delete, and a multi-selection's
                // layout row brings one more.
                let ai = usize::from(self.config.ai_enabled());
                let group = usize::from(self.groupable_selection());
                let background = usize::from(self.selected_image_file().is_some());
                let layout = usize::from(self.selected.len() > 1);
                let rows = ai + group + background + layout + 1;
                let rules = ai + group + background + layout + 1;
                (self.node_menu_width(), column(Some(36.0), rows, rules))
            }
            // The colour row, then a label field, the arrow chips and Delete —
            // each a row's height — a rule between each.
            ContextMenuKind::Link => (self.node_menu_width(), column(Some(36.0), 3, 3)),
        };
        Size::new(width + PAD, height + PAD)
    }

    /// Whether the node is within (or near) the viewport.
    pub(super) fn node_visible(&self, node: &crate::model::CanvasNode) -> bool {
        let rect = self.camera.rect_to_screen(node_world_rect(node));
        let margin = 0.25 * self.camera.viewport.width.max(self.camera.viewport.height);
        let viewport = Rectangle::new(
            Point::new(-margin, -margin),
            Size::new(
                self.camera.viewport.width + margin * 2.0,
                self.camera.viewport.height + margin * 2.0,
            ),
        );
        viewport.intersects(&rect)
    }

    pub(super) fn content_bounds(&self) -> Rectangle {
        let mut min = Point::new(f32::MAX, f32::MAX);
        let mut max = Point::new(f32::MIN, f32::MIN);

        for node in &self.nodes {
            min.x = min.x.min(node.x);
            min.y = min.y.min(node.y);
            max.x = max.x.max(node.x + node.width);
            max.y = max.y.max(node.y + node.height);
        }

        if self.nodes.is_empty() {
            Rectangle::new(Point::ORIGIN, Size::new(1.0, 1.0))
        } else {
            Rectangle::new(min, Size::new(max.x - min.x, max.y - min.y))
        }
    }
}

/// Cmd+B/I wrap the selection; Cmd+Z / Cmd+Shift+Z drive our text-level undo;
/// Cmd+Enter commits the edit; Cmd+Backspace deletes the previous word;
/// Cmd+Up/Down jump to the document ends (iced's default only remaps
/// Cmd+Left/Right to line ends), with Shift extending the selection. Everything
/// else keeps the default binding. `command()` is Cmd on macOS and Ctrl on
/// Windows/Linux, so these are platform-correct.
///
/// Letter chords match on the *latin* key for the physical position (same trick
/// iced uses for copy/paste), so they fire regardless of the active keyboard
/// layout.
fn editor_key_binding(
    key_press: text_editor::KeyPress,
) -> Option<text_editor::Binding<Message>> {
    use iced::keyboard::Key;
    use iced::keyboard::key::Named;

    // Delete the word to the left: select it, then delete it.
    let delete_word_left = || {
        Some(text_editor::Binding::Sequence(vec![
            text_editor::Binding::Select(text_editor::Motion::WordLeft),
            text_editor::Binding::Backspace,
        ]))
    };
    // On macOS, Option+Backspace (the standard delete-word chord — and what
    // Ctrl+Backspace surfaces as here) also deletes the previous word,
    // alongside the Cmd+Backspace handled in the `command()` block below.
    // (Elsewhere `command()` is Ctrl, so that block already covers
    // Ctrl+Backspace.)
    #[cfg(target_os = "macos")]
    if (key_press.modifiers.alt() || key_press.modifiers.control())
        && matches!(key_press.key, Key::Named(Named::Backspace))
    {
        return delete_word_left();
    }

    if key_press.modifiers.command() {
        let latin = key_press.key.to_latin(key_press.physical_key);
        match (latin, &key_press.key) {
            (Some('b'), _) => {
                return Some(text_editor::Binding::Custom(Message::WrapSelection("**")));
            }
            (Some('i'), _) => {
                return Some(text_editor::Binding::Custom(Message::WrapSelection("*")));
            }
            (Some('z'), _) => {
                return Some(text_editor::Binding::Custom(if key_press.modifiers.shift() {
                    Message::RedoEdit
                } else {
                    Message::UndoEdit
                }));
            }
            // Cmd/Ctrl+Enter commits (Enter alone is a newline, since cards are
            // multi-line).
            (_, Key::Named(Named::Enter)) => {
                return Some(text_editor::Binding::Custom(Message::FinishEditing));
            }
            // Cmd/Ctrl+Backspace deletes the word to the left.
            (_, Key::Named(Named::Backspace)) => {
                return delete_word_left();
            }
            (_, Key::Named(named)) => {
                let motion = match named {
                    Named::ArrowUp => Some(text_editor::Motion::DocumentStart),
                    Named::ArrowDown => Some(text_editor::Motion::DocumentEnd),
                    _ => None,
                };
                if let Some(motion) = motion {
                    return Some(if key_press.modifiers.shift() {
                        text_editor::Binding::Select(motion)
                    } else {
                        text_editor::Binding::Move(motion)
                    });
                }
            }
            _ => {}
        }
    }
    // Return continues a list or a quote, Obsidian's way; Shift+Return is the
    // plain line break inside an item, as it is there.
    if matches!(key_press.key, Key::Named(Named::Enter)) && !key_press.modifiers.shift() {
        return Some(text_editor::Binding::Custom(Message::EditorReturn));
    }
    text_editor::Binding::from_key_press(key_press)
}

/// A group's caption is one line, so Return there — Shift+Return too — ends the
/// edit (`App::editor_return`). Everything else is the card editor's.
fn caption_key_binding(
    key_press: text_editor::KeyPress,
) -> Option<text_editor::Binding<Message>> {
    use iced::keyboard::Key;
    use iced::keyboard::key::Named;

    if matches!(key_press.key, Key::Named(Named::Enter)) {
        return Some(text_editor::Binding::Custom(Message::EditorReturn));
    }
    editor_key_binding(key_press)
}

/// The board menu's cluster rows' words: the selected clusters', or all of
/// them — the rows themselves and the menu's width both read them.
fn cluster_menu_words(selected: bool) -> (&'static str, &'static str) {
    if selected {
        ("Tidy selected clusters", "Gather selected clusters")
    } else {
        ("Tidy clusters", "Gather clusters")
    }
}
