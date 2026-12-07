// SPDX-License-Identifier: GPL-3.0-or-later
//! Devices tab (hub child devices) and Pairing tab (wireless receiver slots).

use crate::ui::components as widgets;
use egui::{Align2, Pos2, Rect, Sense, Stroke, Vec2};
use halod_shared::commands::{DaemonCommand, DeviceOp};
use halod_shared::types::{
    DeviceCapability, DeviceType, PairingCandidate, PairingPasskey, PairingSlot, PairingState,
    PairingStatus, PasskeyClick, WireDevice,
};

use super::{DeviceUi, TabCtx};
use crate::domain::models::device as model;
use crate::domain::state::Page;
use crate::domain::tour;
use crate::domain::tour::AnchorId;
use crate::runtime::ipc;
use crate::ui::icons;
use crate::ui::theme;
use halod_shared::ids::DeviceId;

pub fn show(ui: &mut egui::Ui, ctx: &TabCtx, page: &mut Page) {
    let children: Vec<WireDevice> = ctx
        .dev
        .capabilities
        .iter()
        .find_map(|c| match c {
            DeviceCapability::Children(ch) => Some(ch.clone()),
            _ => None,
        })
        .unwrap_or_default();

    let card = ui.scope(|ui| {
        titled_list_card(ui, &t!("device.children_connected_devices"), |ui| {
            if children.is_empty() {
                let (row, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 46.0), Sense::hover());
                ui.painter().text(
                    Pos2::new(row.left() + 18.0, row.center().y),
                    Align2::LEFT_CENTER,
                    t!("device.children_no_child_devices"),
                    theme::body_md(),
                    theme::TEXT_FAINT,
                );
                return;
            }
            for child in &children {
                if child_row(ui, child) {
                    *page = Page::Device(child.id.clone());
                }
            }
        });
    });
    tour::anchor(ui.ctx(), AnchorId::TabChildrenList, card.response.rect);
}

/// The shared card shell of the child-device and pairing-slot lists: `CARD_BG`
/// surface, 48 px title row over a soft divider, then zero-spaced list rows.
fn titled_list_card(ui: &mut egui::Ui, title: &str, body: impl FnOnce(&mut egui::Ui)) {
    widgets::card_frameless(ui, |ui| {
        let (title_rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 48.0), Sense::hover());
        ui.painter().text(
            Pos2::new(title_rect.left() + 18.0, title_rect.center().y),
            Align2::LEFT_CENTER,
            title,
            theme::heading(),
            theme::TEXT,
        );
        ui.painter().line_segment(
            [title_rect.left_bottom(), title_rect.right_bottom()],
            Stroke::new(1.0, theme::BORDER_SOFT),
        );
        ui.style_mut().spacing.item_spacing = egui::vec2(0.0, 0.0);
        body(ui);
    });
}

fn child_row(ui: &mut egui::Ui, d: &WireDevice) -> bool {
    device_row(ui, d.device_type, &d.name)
}

fn device_row(ui: &mut egui::Ui, device_type: DeviceType, name: &str) -> bool {
    let (row, resp) = widgets::hover_row(ui, 52.0, false);
    let p = ui.painter();
    p.line_segment(
        [row.left_bottom(), row.right_bottom()],
        Stroke::new(1.0, theme::BORDER_SOFT),
    );

    let cy = row.center().y;
    let badge_rect = Rect::from_center_size(Pos2::new(row.left() + 35.0, cy), Vec2::splat(34.0));
    p.rect_filled(badge_rect, 8.0, theme::TILE_BG);
    let glyph = Rect::from_center_size(badge_rect.center(), Vec2::splat(20.0));
    icons::draw_device(p, glyph, device_type, theme::TEXT_DIM);
    p.text(
        Pos2::new(badge_rect.right() + 12.0, cy),
        Align2::LEFT_CENTER,
        name,
        theme::medium(13.0),
        theme::TEXT,
    );
    p.text(
        Pos2::new(row.right() - 18.0, cy),
        Align2::RIGHT_CENTER,
        model::device_type_label(device_type),
        theme::body_sm(),
        theme::TEXT_MUT,
    );
    resp.clicked()
}

pub fn pairing(ui: &mut egui::Ui, ctx: &TabCtx, st: &mut DeviceUi) {
    let Some(ps) = ctx.dev.capabilities.iter().find_map(|c| match c {
        DeviceCapability::Pairing(p) => Some(p.clone()),
        _ => None,
    }) else {
        return;
    };
    let id = ctx.dev.id.clone();

    let cols_resp = ui.scope(|ui| {
        ui.columns(2, |cols| {
            receiver_panel(&mut cols[0], &id, ctx, &ps);
            slots_panel(&mut cols[1], &id, &ps, &mut st.pending_unpair);
        });
    });
    tour::anchor(ui.ctx(), AnchorId::TabPairing, cols_resp.response.rect);
    if let Some((slot, _)) = widgets::confirm_delete_dialog(
        ui.ctx(),
        "unpair_confirm",
        &t!(
            "device.children_unpair_title",
            name = st
                .pending_unpair
                .as_ref()
                .map(|(_, name)| name.as_str())
                .unwrap_or_default()
        ),
        &t!(
            "device.children_unpair_confirm",
            name = st
                .pending_unpair
                .as_ref()
                .map(|(_, name)| name.as_str())
                .unwrap_or_default()
        ),
        &t!("device.children_unpair"),
        &mut st.pending_unpair,
    ) {
        ipc::send(ctx.cmd, unpair_command(&id, slot));
    }
}

fn unpair_command(id: &DeviceId, slot: u8) -> DaemonCommand {
    DaemonCommand::Device {
        device_id: id.clone(),
        op: DeviceOp::ReceiverUnpair { slot },
    }
}

fn pair_candidate_command(id: &DeviceId, candidate_id: &str) -> DaemonCommand {
    DaemonCommand::Device {
        device_id: id.clone(),
        op: DeviceOp::ReceiverPairCandidate {
            candidate_id: candidate_id.to_owned(),
        },
    }
}

const PAIR_TIMEOUT_SECS: u8 = 30;

#[derive(Debug, PartialEq)]
enum PairingPhase<'a> {
    Idle,
    Listening,
    Discovering(&'a [PairingCandidate]),
    Passkey(&'a PairingPasskey),
}

fn pairing_phase(ps: &PairingStatus, cancelled: bool) -> PairingPhase<'_> {
    if cancelled {
        return PairingPhase::Idle;
    }
    match (ps.state, &ps.passkey) {
        (PairingState::Listening, _) => PairingPhase::Listening,
        (PairingState::Passkey, Some(passkey)) => PairingPhase::Passkey(passkey),
        (PairingState::Discovering | PairingState::Passkey, _) => {
            PairingPhase::Discovering(&ps.candidates)
        }
        (PairingState::Idle | PairingState::Paired | PairingState::Error, _) => PairingPhase::Idle,
    }
}

fn click_sequence(clicks: &[PasskeyClick]) -> String {
    clicks
        .iter()
        .map(|click| match click {
            PasskeyClick::Left => t!("device.children_click_left"),
            PasskeyClick::Right => t!("device.children_click_right"),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

fn passkey_instruction(ui: &mut egui::Ui, passkey: &PairingPasskey) {
    if let Some(digits) = &passkey.digits {
        ui.label(
            egui::RichText::new(digits)
                .font(theme::semibold(30.0))
                .color(theme::TEXT),
        );
        ui.add_space(theme::SPACE_8);
        ui.label(
            egui::RichText::new(t!("device.children_type_passkey"))
                .font(theme::body_md())
                .color(theme::TEXT_DIM),
        );
    }
    if !passkey.clicks.is_empty() {
        ui.label(
            egui::RichText::new(t!("device.children_click_passkey"))
                .font(theme::body_md())
                .color(theme::TEXT_DIM),
        );
        ui.add_space(theme::SPACE_8);
        ui.label(
            egui::RichText::new(click_sequence(&passkey.clicks))
                .font(theme::medium(13.0))
                .color(theme::TEXT),
        );
    }
}

fn receiver_panel(ui: &mut egui::Ui, id: &DeviceId, ctx: &TabCtx, ps: &PairingStatus) {
    let state_key = egui::Id::unique(("pair_started", id));
    let cancel_key = egui::Id::unique(("pair_cancelled", id));
    let now = ui.ctx().input(|i| i.time);

    let cancelled = ui
        .ctx()
        .data(|d| d.get_temp::<bool>(cancel_key).unwrap_or(false));
    let phase = pairing_phase(ps, cancelled);
    let listening = phase == PairingPhase::Listening;

    // Track when listening started; clear when not listening.
    if listening {
        let already_set = ui.ctx().data(|d| d.get_temp::<f64>(state_key).is_some());
        if !already_set {
            ui.ctx().data_mut(|d| d.insert_temp(state_key, now));
        }
    } else {
        ui.ctx().data_mut(|d| d.remove::<f64>(state_key));
    }

    let remaining_secs: u8 = if listening {
        let started = ui
            .ctx()
            .data(|d| d.get_temp::<f64>(state_key).unwrap_or(now));
        let elapsed = (now - started).min(u8::MAX as f64) as u8;
        PAIR_TIMEOUT_SECS.saturating_sub(elapsed)
    } else {
        0
    };

    widgets::card(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.label(
                egui::RichText::new(&ctx.dev.name)
                    .font(theme::title())
                    .color(theme::TEXT),
            );
            widgets::section_label(ui, &t!("device.children_receiver"));
            ui.add_space(20.0);

            // Big 120px circle
            let r = 60.0_f32;
            let (circ_rect, _) = ui.allocate_exact_size(Vec2::splat(r * 2.0), Sense::hover());
            let center = circ_rect.center();
            let p = ui.painter();

            if listening {
                let fraction = f32::from(remaining_secs) / f32::from(PAIR_TIMEOUT_SECS.max(1));
                widgets::ring_gauge(p, center, r * 2.0, fraction, theme::CYAN);
                p.text(
                    center,
                    Align2::CENTER_CENTER,
                    remaining_secs.to_string(),
                    theme::semibold(30.0),
                    theme::TEXT,
                );
                ui.ctx().request_repaint();
            } else if phase != PairingPhase::Idle {
                p.circle_filled(center, r, theme::TILE_BG);
                p.circle_stroke(center, r, Stroke::new(2.0, theme::CYAN));
                p.text(
                    center,
                    Align2::CENTER_CENTER,
                    "…",
                    theme::body(30.0),
                    theme::TEXT_DIM,
                );
            } else {
                p.circle_filled(center, r, theme::TILE_BG);
                p.circle_stroke(center, r, Stroke::new(1.0, theme::BORDER_INNER));
                p.text(
                    center,
                    Align2::CENTER_CENTER,
                    "+",
                    theme::body(30.0),
                    theme::TEXT_DIM,
                );
            }

            ui.add_space(theme::SPACE_9);

            let used = ps.slots.len();
            let max = ps.max_slots as usize;

            if phase != PairingPhase::Idle {
                match phase {
                    PairingPhase::Discovering([]) => {
                        ui.label(
                            egui::RichText::new(t!("device.children_discovering"))
                                .font(theme::body_md())
                                .color(theme::TEXT_DIM),
                        );
                    }
                    PairingPhase::Discovering(candidates) => {
                        ui.label(
                            egui::RichText::new(t!("device.children_pick_candidate"))
                                .font(theme::body_md())
                                .color(theme::TEXT_DIM),
                        );
                        ui.add_space(theme::SPACE_8);
                        for candidate in candidates {
                            if device_row(ui, candidate.kind, &candidate.name) {
                                ipc::send(ctx.cmd, pair_candidate_command(id, &candidate.id));
                            }
                        }
                    }
                    PairingPhase::Passkey(passkey) => passkey_instruction(ui, passkey),
                    PairingPhase::Listening => {
                        ui.label(
                            egui::RichText::new(t!("device.children_hold_pair_button"))
                                .font(theme::body_md())
                                .color(theme::TEXT_DIM),
                        );
                    }
                    PairingPhase::Idle => {}
                }
                ui.add_space(theme::SPACE_8);
                if widgets::button(
                    ui,
                    &t!("device.children_cancel"),
                    widgets::ButtonKind::Secondary,
                    egui::vec2(90.0, 36.0),
                )
                .clicked()
                {
                    ui.ctx().data_mut(|d| d.insert_temp(cancel_key, true));
                    ipc::send(
                        ctx.cmd,
                        halod_shared::commands::DaemonCommand::Device {
                            device_id: id.clone(),
                            op: DeviceOp::ReceiverStopPairing,
                        },
                    );
                }
            } else {
                ui.label(
                    egui::RichText::new(t!("device.children_slots_in_use", used = used, max = max))
                        .font(theme::body_md())
                        .color(theme::TEXT_MUT),
                );
                ui.add_space(theme::SPACE_8);
                if widgets::button(
                    ui,
                    &t!("device.children_pair_new_device"),
                    widgets::ButtonKind::Primary,
                    egui::vec2(130.0, 36.0),
                )
                .clicked()
                {
                    ui.ctx().data_mut(|d| d.remove::<bool>(cancel_key));
                    ipc::send(
                        ctx.cmd,
                        halod_shared::commands::DaemonCommand::Device {
                            device_id: id.clone(),
                            op: DeviceOp::ReceiverStartPairing {
                                timeout_secs: PAIR_TIMEOUT_SECS,
                            },
                        },
                    );
                }
            }
        });
    });
}

fn slots_panel(
    ui: &mut egui::Ui,
    id: &DeviceId,
    ps: &PairingStatus,
    pending_unpair: &mut Option<(u8, String)>,
) {
    titled_list_card(ui, &t!("device.children_paired_slots"), |ui| {
        let max = ps
            .max_slots
            .max(ps.slots.iter().map(|s| s.slot).max().unwrap_or(0));
        for i in 1..=max {
            let slot = ps.slots.iter().find(|s| s.slot == i);
            if let Some(name) = pair_slot_row(ui, id, i, slot) {
                *pending_unpair = Some((i, name));
            }
        }
    });
}

fn pair_slot_row(
    ui: &mut egui::Ui,
    id: &DeviceId,
    slot_idx: u8,
    slot: Option<&PairingSlot>,
) -> Option<String> {
    let (row, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), Sense::hover());
    let p = ui.painter();
    p.line_segment(
        [row.left_bottom(), row.right_bottom()],
        Stroke::new(1.0, theme::BORDER_SOFT),
    );
    let cy = row.center().y;
    let dot = Pos2::new(row.left() + 22.0, cy);
    let name_x = dot.x + 16.0;
    let slot_label = t!("devtabs.slot_n", n = slot_idx);

    let Some(slot) = slot else {
        p.circle_filled(dot, 4.0, theme::BORDER_INNER);
        p.text(
            Pos2::new(name_x, cy - 9.0),
            Align2::LEFT_CENTER,
            slot_label,
            theme::medium(13.0),
            theme::TEXT_DIM,
        );
        p.text(
            Pos2::new(name_x, cy + 9.0),
            Align2::LEFT_CENTER,
            t!("device.children_available"),
            theme::body_sm(),
            theme::TEXT_MUT,
        );
        return None;
    };
    p.circle_filled(dot, 4.0, theme::ONLINE);
    p.text(
        Pos2::new(name_x, cy - 9.0),
        Align2::LEFT_CENTER,
        &slot.name,
        theme::medium(13.0),
        theme::TEXT,
    );
    p.text(
        Pos2::new(name_x, cy + 9.0),
        Align2::LEFT_CENTER,
        slot_label,
        theme::body_sm(),
        theme::TEXT_MUT,
    );
    let btn = Rect::from_min_size(
        Pos2::new(row.right() - 18.0 - 76.0, cy - 15.0),
        Vec2::new(76.0, 30.0),
    );
    if widgets::button_at(
        ui,
        btn,
        egui::Id::unique(("unpair", id, slot_idx)),
        &t!("device.children_unpair"),
        widgets::ButtonKind::Danger,
    )
    .clicked()
    {
        return Some(slot.name.clone());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirming_an_unpair_targets_the_receiver_slot() {
        let command = unpair_command(&"rx-1".parse().unwrap(), 2);
        assert!(matches!(
            command,
            DaemonCommand::Device { device_id, op: DeviceOp::ReceiverUnpair { slot: 2 } } if device_id == "rx-1"
        ));
    }

    fn status(state: PairingState) -> PairingStatus {
        PairingStatus {
            state,
            max_slots: 6,
            ..Default::default()
        }
    }

    #[test]
    fn a_unifying_receiver_listens_without_candidates_or_passkey() {
        assert_eq!(
            pairing_phase(&status(PairingState::Listening), false),
            PairingPhase::Listening
        );
        for state in [
            PairingState::Idle,
            PairingState::Paired,
            PairingState::Error,
        ] {
            assert_eq!(pairing_phase(&status(state), false), PairingPhase::Idle);
        }
    }

    #[test]
    fn cancelling_hides_every_active_phase() {
        for state in [
            PairingState::Listening,
            PairingState::Discovering,
            PairingState::Passkey,
        ] {
            assert_eq!(pairing_phase(&status(state), true), PairingPhase::Idle);
        }
    }

    #[test]
    fn discovery_lists_candidates_and_a_passkey_replaces_them() {
        let mut ps = status(PairingState::Discovering);
        ps.candidates = vec![PairingCandidate {
            id: "aa".into(),
            name: "Keys".into(),
            kind: DeviceType::Keyboard,
        }];
        assert_eq!(
            pairing_phase(&ps, false),
            PairingPhase::Discovering(&ps.candidates)
        );
        ps.state = PairingState::Passkey;
        assert_eq!(
            pairing_phase(&ps, false),
            PairingPhase::Discovering(&ps.candidates),
            "a passkey state without a passkey keeps waiting"
        );
        let passkey = PairingPasskey {
            digits: Some("123456".into()),
            clicks: vec![],
        };
        ps.passkey = Some(passkey.clone());
        assert_eq!(pairing_phase(&ps, false), PairingPhase::Passkey(&passkey));
    }

    #[test]
    fn click_sequence_keeps_the_order_of_every_click() {
        let clicks = [PasskeyClick::Right, PasskeyClick::Left, PasskeyClick::Left];
        assert_eq!(click_sequence(&clicks), "Right · Left · Left");
        assert_eq!(click_sequence(&[]), "");
    }

    #[test]
    fn picking_a_candidate_targets_the_receiver() {
        let command = pair_candidate_command(&"rx-1".parse().unwrap(), "aa");
        assert!(matches!(
            command,
            DaemonCommand::Device { device_id, op: DeviceOp::ReceiverPairCandidate { candidate_id } }
                if device_id == "rx-1" && candidate_id == "aa"
        ));
    }

    #[test]
    fn a_click_alone_sends_nothing_until_the_dialog_confirms() {
        let mut pending = Some((1u8, "Mouse".to_string()));
        assert_eq!(
            widgets::resolve_delete_confirm(&mut pending, false, false),
            None
        );
        assert!(pending.is_some());
        assert_eq!(
            widgets::resolve_delete_confirm(&mut pending, false, true),
            None
        );
        assert!(pending.is_none());
    }
}
