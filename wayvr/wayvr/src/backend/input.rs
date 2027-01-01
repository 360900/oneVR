use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use glam::{Affine3A, Quat, Vec2, Vec3, Vec3A};

use idmap_derive::IntegerId;
use smallvec::{SmallVec, smallvec};
use strum::{AsRefStr, EnumIs};
use wayvr_ipc::packet_client::{HandsfreeAction, HandsfreeParams};
use wlx_common::common::LeftRight;
use wlx_common::windowing::{OverlayWindowState, Positioning};

use crate::backend::hand_grab::{self, HandDepth, HandStretch};
use crate::backend::task::{InputTask, OverlayTask};
use crate::overlays::anchor::{ANCHOR_NAME, GRAB_HELP_NAME};
use crate::overlays::watch::WATCH_NAME;
use crate::state::{AppSession, AppState};
use crate::subsystem::hid::WheelDelta;
use crate::subsystem::input::InputFocus;
use crate::windowing::backend::OverlayEventData;
use crate::windowing::manager::OverlayWindowManager;
use crate::windowing::window::{self, OverlayCategory, OverlayWindowData, realign, scalar_scale};
use crate::windowing::{OverlayID, OverlaySelector, raycast_overlay};

use super::task::TaskType;

#[derive(Clone, Default)]
pub struct HoverResult {
    pub haptics: Option<Haptics>,
    /// If true, the laser shows at this position and no further raycasting will be done.
    pub consume: bool,
}

impl HoverResult {
    pub fn consume() -> Self {
        HoverResult {
            consume: true,
            ..Default::default()
        }
    }
}

pub struct TrackedDevice {
    pub soc: Option<f32>,
    pub charging: bool,
    pub role: TrackedDeviceRole,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, IntegerId, AsRefStr)]
pub enum TrackedDeviceRole {
    None,
    Hmd,
    LeftHand,
    RightHand,
    Tracker,
}

#[derive(Debug, Eq, PartialEq, Clone, Copy, EnumIs)]
pub enum FocusPickState {
    None,
    /// aiming to pick the focus
    Aiming,
    /// picking the focus. this will be consumed on valid on_hover
    Picking,
}

pub struct InputState {
    pub hmd: Affine3A,
    pub ipd: f32,
    pub eye_gaze: Option<Affine3A>,
    pub pointers: [Pointer; 2],
    pub devices: Vec<TrackedDevice>,
    pub handsfree_state: PointerState,
    pub picking_focus: FocusPickState,
    processes: Vec<Child>,
    disable_lerp_until: Instant,
    pub head_yaw_total: f64,
    head_last_yaw: Option<f64>,
    pub head: HeadInput,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HeadInput {
    pub now: PointerState,
    pub before: PointerState,
}

impl InputState {
    pub fn new() -> Self {
        Self {
            hmd: Affine3A::IDENTITY,
            ipd: 0.0,
            eye_gaze: None,
            pointers: [Pointer::new(0), Pointer::new(1)],
            devices: Vec::new(),
            processes: Vec::new(),
            handsfree_state: PointerState::default(),
            picking_focus: FocusPickState::None,
            disable_lerp_until: Instant::now(),
            head_yaw_total: 0.0,
            head_last_yaw: None,
            head: HeadInput::default(),
        }
    }

    pub fn just_pressed(&self, action: impl Fn(&PointerState) -> bool) -> bool {
        self.pointers
            .iter()
            .map(|p| (&p.now, &p.before))
            .chain(std::iter::once((&self.head.now, &self.head.before)))
            .any(|(now, before)| action(now) && !action(before))
    }

    pub fn should_disable_lerp(&self) -> bool {
        self.disable_lerp_until > Instant::now()
    }

    pub fn stop_picking(&mut self) {
        if !self.picking_focus.is_none() {
            self.picking_focus = FocusPickState::None;
            self.disable_lerp_until = Instant::now() + Duration::from_millis(250);
        }
    }

    fn update_head_rot(&mut self) {
        let orientation = Quat::from_mat3a(&self.hmd.matrix3);

        let qy = orientation.y as f64;
        let qw = orientation.w as f64;

        if qy * qy + qw * qw < 1e-10 {
            debug_assert!(false);
            return;
        }

        let yaw = 2.0 * qy.atan2(qw);
        if !yaw.is_finite() {
            debug_assert!(false);
            return;
        }

        let Some(last) = self.head_last_yaw else {
            self.head_last_yaw = Some(yaw);
            return;
        };

        let mut delta = (yaw - last).rem_euclid(std::f64::consts::TAU);
        if delta > std::f64::consts::PI {
            delta -= std::f64::consts::TAU;
        }

        if delta.abs() <= std::f64::consts::PI / 4.0 {
            self.head_yaw_total -= delta;
        }

        self.head_last_yaw = Some(yaw);
    }

    pub fn apply_handsfree_action(&mut self, params: HandsfreeParams) {
        const fn set_true(v: &mut bool) {
            *v = true;
        }
        const fn set_false(v: &mut bool) {
            *v = false;
        }
        const fn toggle(v: &mut bool) {
            *v = !*v;
        }

        let (action, apply) = match params {
            HandsfreeParams::SetMode(_) => {
                return;
            }
            HandsfreeParams::Press(action) => (action, set_true as fn(&mut bool)),
            HandsfreeParams::Release(action) => (action, set_false as fn(&mut bool)),
            HandsfreeParams::Toggle(action) => (action, toggle as fn(&mut bool)),
            HandsfreeParams::Scroll(val) => {
                self.handsfree_state.scroll_y = val;
                return;
            }
        };

        match action {
            HandsfreeAction::Click => apply(&mut self.handsfree_state.click),
            HandsfreeAction::RightModifier => apply(&mut self.handsfree_state.click_modifier_right),
            HandsfreeAction::MiddleModifier => {
                apply(&mut self.handsfree_state.click_modifier_middle);
            }
            HandsfreeAction::Grab => apply(&mut self.handsfree_state.grab),
        }
    }

    pub fn handle_task(&mut self, task: InputTask) {
        match task {
            InputTask::Haptics { device, haptics } => {
                if let Some(pointer) = self.pointers.get_mut(device) {
                    pointer.pending_haptics = Some(haptics);
                } else {
                    log::warn!("Can't trigger haptics on non-existing device: {device}");
                }
            }
        }
    }

    pub const fn pre_update(&mut self) {
        self.pointers[0].before = self.pointers[0].now;
        self.pointers[1].before = self.pointers[1].now;
        self.head.before = self.head.now;
    }

    pub fn post_update(&mut self, session: &AppSession) {
        self.update_head_rot();

        for hand in &mut self.pointers {
            #[cfg(debug_assertions)]
            debug_print_hand(hand);

            if hand.now.click {
                hand.last_click = Instant::now();
            }

            // Prevent the mode from changing during a click
            if !hand.before.click {
                if hand.now.click_modifier_right {
                    hand.interaction.mode = PointerMode::Right;
                } else if hand.now.click_modifier_middle {
                    hand.interaction.mode = PointerMode::Middle;
                } else {
                    let hmd_up = self.hmd.transform_vector3a(Vec3A::Y);
                    let dot = hmd_up.dot(hand.pose.transform_vector3a(Vec3A::X))
                        * 2.0f32.mul_add(-(hand.idx as f32), 1.0);

                    hand.interaction.mode = if dot < -0.85 {
                        PointerMode::Right
                    } else if dot > 0.7 {
                        PointerMode::Middle
                    } else {
                        PointerMode::Left
                    };

                    let middle_click_orientation = false;
                    let right_click_orientation = false;
                    match hand.interaction.mode {
                        PointerMode::Middle => {
                            if !middle_click_orientation {
                                hand.interaction.mode = PointerMode::Left;
                            }
                        }
                        PointerMode::Right if !right_click_orientation => {
                            hand.interaction.mode = PointerMode::Left;
                        }
                        _ => {}
                    }
                }
            }

            if hand.now.alt_click != hand.before.alt_click {
                // Reap previous processes
                self.processes
                    .retain_mut(|child| !matches!(child.try_wait(), Ok(Some(_))));

                let mut args = if hand.now.alt_click {
                    session.config.alt_click_down.iter()
                } else {
                    session.config.alt_click_up.iter()
                };

                if let Some(program) = args.next()
                    && let Ok(child) = Command::new(program).args(args).spawn()
                {
                    self.processes.push(child);
                }
            }
        }
    }
}

#[cfg(debug_assertions)]
fn debug_print_hand(hand: &Pointer) {
    {
        if hand.now.click != hand.before.click {
            log::debug!("Hand {}: click {}", hand.idx, hand.now.click);
        }
        if hand.now.grab != hand.before.grab {
            log::debug!("Hand {}: grab {}", hand.idx, hand.now.grab);
        }
        if hand.now.grab_float != hand.before.grab_float {
            log::debug!("Hand {}: grab {}", hand.idx, hand.now.grab);
        }
        if hand.now.alt_click != hand.before.alt_click {
            log::debug!("Hand {}: alt_click {}", hand.idx, hand.now.alt_click);
        }
        if hand.now.show_hide != hand.before.show_hide {
            log::debug!("Hand {}: show_hide {}", hand.idx, hand.now.show_hide);
        }
        if hand.now.toggle_dashboard != hand.before.toggle_dashboard {
            log::debug!(
                "Hand {}: toggle_dashboard {}",
                hand.idx,
                hand.now.toggle_dashboard
            );
        }
        if hand.now.space_drag != hand.before.space_drag {
            log::debug!("Hand {}: space_drag {}", hand.idx, hand.now.space_drag);
        }
        if hand.now.space_rotate != hand.before.space_rotate {
            log::debug!("Hand {}: space_rotate {}", hand.idx, hand.now.space_rotate);
        }
        if hand.now.space_reset != hand.before.space_reset {
            log::debug!("Hand {}: space_reset {}", hand.idx, hand.now.space_reset);
        }
        if hand.now.click_modifier_right != hand.before.click_modifier_right {
            log::debug!(
                "Hand {}: click_modifier_right {}",
                hand.idx,
                hand.now.click_modifier_right
            );
        }
        if hand.now.click_modifier_middle != hand.before.click_modifier_middle {
            log::debug!(
                "Hand {}: click_modifier_middle {}",
                hand.idx,
                hand.now.click_modifier_middle
            );
        }
    }
}

pub struct InteractionState {
    pub mode: PointerMode,
    pub grabbed: Option<GrabData>,
    pub clicked_id: Option<OverlayID>,
    /// oneVR: the button `clicked_id` was pressed with, which a release has to match
    pub clicked_mode: PointerMode,
    /// oneVR: the click still held was already released by [`release_click`]
    pub click_released: bool,
    pub hovered_id: Option<OverlayID>,
    pub should_block_input: bool,
    pub should_block_poses: bool,
    pub kbd_block_activated: bool,
}

impl Default for InteractionState {
    fn default() -> Self {
        Self {
            mode: PointerMode::Left,
            grabbed: None,
            clicked_id: None,
            clicked_mode: PointerMode::Left,
            click_released: false,
            hovered_id: None,
            should_block_input: false,
            should_block_poses: false,
            kbd_block_activated: false,
        }
    }
}

pub struct Pointer {
    pub idx: usize,
    pub pose: Affine3A,
    pub raw_pose: Affine3A,
    pub now: PointerState,
    pub before: PointerState,
    pub last_click: Instant,
    pub pending_haptics: Option<Haptics>,
    pub(super) interaction: InteractionState,
    pub tracked: bool,
    pub handsfree: bool,
    /// oneVR: a tracked hand points, not a controller
    pub hand_tracked: bool,
    /// oneVR: the wrist joint of a tracked hand, which the watch sits on
    pub wrist: Option<Affine3A>,
    /// distance of the most recent ray hit on a wayland client window, used for drag n drop
    pub last_wvr_hit_distance: Option<f32>,
}

impl Pointer {
    pub fn new(idx: usize) -> Self {
        debug_assert!(idx == 0 || idx == 1);
        Self {
            idx,
            pose: Affine3A::IDENTITY,
            raw_pose: Affine3A::IDENTITY,
            now: PointerState::default(),
            before: PointerState::default(),
            last_click: Instant::now(),
            pending_haptics: None,
            interaction: InteractionState::default(),
            tracked: false,
            handsfree: false,
            hand_tracked: false,
            wrist: None,
            last_wvr_hit_distance: None,
        }
    }

    pub(super) fn load_hybrid_pose(
        &mut self,
        hmd: Affine3A,
        hmd_tracked: bool,
        eye_gaze: Option<Affine3A>,
    ) {
        const HYBRID_GRID_SPACING_DEGREES: f32 = 22.5;
        const HYBRID_GRID_FOV_DEGREES: f32 = 100.0;

        if !hmd_tracked {
            self.tracked = false;
            return;
        }

        // eye tracking dead → fall back to hmd aim
        let Some(eye_gaze) = eye_gaze else {
            self.tracked = true;
            self.raw_pose = hmd;
            self.pose = hmd;
            return;
        };

        let gaze = hmd
            .inverse()
            .transform_vector3a(eye_gaze.transform_vector3a(Vec3A::NEG_Z));

        if !gaze.is_finite() || gaze.z >= 0.0 {
            self.tracked = false;
            return;
        }

        let step = HYBRID_GRID_SPACING_DEGREES.to_radians();
        let limit = (HYBRID_GRID_FOV_DEGREES * 0.5 / HYBRID_GRID_SPACING_DEGREES).floor();

        let snap = |axis: f32| {
            let index = (axis.atan2(-gaze.z) / step).round().clamp(-limit, limit);
            (index * step).tan()
        };
        let direction = Vec3::new(snap(gaze.x), snap(gaze.y), -1.0).normalize();

        let pose = hmd
            * Affine3A::from_rotation_translation(
                Quat::from_rotation_arc(Vec3::NEG_Z, direction),
                Vec3::ZERO,
            );

        self.tracked = true;
        self.raw_pose = pose;
        self.pose = pose;
    }

    pub const fn hand(&self) -> Option<LeftRight> {
        match self.idx {
            0 => Some(LeftRight::Left),
            1 => Some(LeftRight::Right),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PointerState {
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub click: bool,
    pub grab: bool,
    pub grab_float: bool,
    pub alt_click: bool,
    pub show_hide: bool,
    pub toggle_dashboard: bool,
    pub space_drag: bool,
    pub space_rotate: bool,
    pub space_reset: bool,
    pub click_modifier_right: bool,
    pub click_modifier_middle: bool,
    pub move_mouse: bool,
    pub volume_up: bool,
    pub volume_down: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PointerHit {
    pub pointer: usize,
    pub overlay: OverlayID,
    pub mode: PointerMode,
    pub primary: bool,
    pub uv: Vec2,
}

#[derive(Clone, Copy)]
pub struct Haptics {
    pub intensity: f32,
    pub duration: f32,
    pub frequency: f32,
}

#[derive(Debug, Clone, Copy, Default)]
struct RayHit {
    overlay: OverlayID,
    global_pos: Vec3A,
    local_pos: Vec2,
    dist: f32,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct GrabData {
    pub offset: Affine3A,
    pub grabbed_id: OverlayID,
    pub grab_anchor: bool,
    /// oneVR: a tracked hand pushes and pulls by its reach
    pub hand_depth: Option<HandDepth>,
    /// oneVR: a tracked hand that only resizes the panel the other hand holds
    pub hand_stretch: Option<HandStretch>,
    /// oneVR: the panel's roll when grabbed, which the hand's twist since then turns
    pub roll: f32,
    pub twist: f32,
    /// oneVR: the way from the head to the grabbed panel, which a held set keeps facing along
    pub facing: Vec3A,
    /// oneVR: the hand's roll from level last frame, if it pointed far enough from straight up
    /// or down to have one
    pub last_hand_roll: Option<f32>,
    /// oneVR: a held set goes where the grabbed panel goes, from the anchor it had
    pub anchor_start: Affine3A,
    /// oneVR: the grabbed panel relative to `anchor_start`
    pub panel_in_anchor: Affine3A,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum PointerMode {
    #[default]
    Left,
    Right,
    Middle,
    Special,
}

pub struct PointerLine {
    pub mode: PointerMode,
    pub a: Vec3A,
    pub b: Vec3A,
}

fn populate_lines(
    lines: &mut Vec<PointerLine>,
    pointer: &Pointer,
    maybe_hit: Option<(PointerHit, RayHit)>,
    hmd: &Affine3A,
) {
    let Some((hit, raw_hit)) = maybe_hit else {
        return;
    };

    if pointer.handsfree {
        const HALF_SIZE: f32 = 0.01;

        // horizontal arm
        lines.push(PointerLine {
            mode: hit.mode,
            a: raw_hit.global_pos - (hmd.x_axis * HALF_SIZE),
            b: raw_hit.global_pos + (hmd.x_axis * HALF_SIZE),
        });

        // vertical arm
        lines.push(PointerLine {
            mode: PointerMode::Special,
            a: raw_hit.global_pos - (hmd.y_axis * HALF_SIZE),
            b: raw_hit.global_pos + (hmd.y_axis * HALF_SIZE),
        });
    } else {
        lines.push(PointerLine {
            mode: hit.mode,
            a: pointer.pose.translation,
            b: raw_hit.global_pos,
        });
    }
}

fn update_focus(app: &mut AppState, overlay_input_focus: Option<InputFocus>) {
    if let Some(f) = &overlay_input_focus
        && app.input_state.picking_focus.is_none()
        && app
            .hid_provider
            .set_input_focus(app.wvr_server.as_mut(), *f)
    {
        log::debug!("Setting keyboard focus to {:?}", *f);
    }
}

pub fn interact<O>(
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
    lines: &mut Vec<PointerLine>,
) -> [Option<Haptics>; 2]
where
    O: Default,
{
    let hits = if app.input_state.pointers[1].last_click > app.input_state.pointers[0].last_click {
        let right = interact_hand(1, overlays, app);
        let left = interact_hand(0, overlays, app);
        [left, right]
    } else {
        let left = interact_hand(0, overlays, app);
        let right = interact_hand(1, overlays, app);
        [left, right]
    };

    for (idx, hit) in hits.iter().enumerate() {
        populate_lines(
            lines,
            &app.input_state.pointers[idx],
            hit.0,
            &app.input_state.hmd,
        );
    }

    crate::overlays::drag_item::update_position(overlays, app);

    [hits[0].1, hits[1].1]
}

fn interact_hand<O>(
    idx: usize,
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
) -> (Option<(PointerHit, RayHit)>, Option<Haptics>)
where
    O: Default,
{
    let mut pointer = &mut app.input_state.pointers[idx];
    let pending_haptics = pointer.pending_haptics.take();

    if !pointer.tracked {
        pointer.interaction.should_block_input = false;
        pointer.interaction.should_block_poses = false;
        pointer.interaction.kbd_block_activated = false;
        // oneVR: a click let go of while untracked
        if !pointer.now.click {
            release_click(idx, overlays, app);
        }
        return (None, pending_haptics); // no hit
    }

    // already grabbing, ignore everything else
    if let Some(grab_data) = pointer.interaction.grabbed {
        // oneVR: a grab ends the click it started with, as a hand's fist that pinched on the way;
        // the release would never reach the panel, which kept the button down
        release_click(idx, overlays, app);
        let pointer = &mut app.input_state.pointers[idx];
        if let Some(grabbed) = overlays.mut_by_id(grab_data.grabbed_id) {
            handle_grabbed(idx, grabbed, app);
        } else {
            log::warn!("Grabbed overlay {:?} does not exist", grab_data.grabbed_id);
            pointer.interaction.grabbed = None;
        }
        return (None, pending_haptics);
    }

    let hovered_id = pointer.interaction.hovered_id.take();
    let (Some((mut hit, raw_hit)), haptics) = get_nearest_hit(idx, overlays, app) else {
        if let Some(wvr_server) = app.wvr_server.as_mut() {
            wvr_server.clear_dnd_focus(idx);
        }
        handle_no_hit(idx, hovered_id, overlays, app);
        return (None, pending_haptics); // no hit
    };

    let hit_is_wayvr = overlays
        .iter()
        .find(|(id, _)| *id == hit.overlay)
        .is_some_and(|(_, overlay)| overlay.config.category == OverlayCategory::WayVR);

    if hit_is_wayvr {
        app.input_state.pointers[idx].last_wvr_hit_distance = Some(raw_hit.dist);
    } else if let Some(wvr_server) = app.wvr_server.as_mut() {
        wvr_server.clear_dnd_focus(idx);
    }

    // focus change
    if let Some(hovered_id) = hovered_id
        && hovered_id != hit.overlay
        && let Some(old_hovered) = overlays.mut_by_id(hovered_id)
    {
        if old_hovered.primary_pointer.is_some_and(|i| i == idx) {
            old_hovered.primary_pointer = None;
        }
        log::debug!("{} on_left (focus changed)", old_hovered.config.name);
        old_hovered.config.backend.on_left(app, idx);
        old_hovered.hover_pointers[idx] = false;
        if !old_hovered.hover_pointers.iter().any(|x| *x) {
            overlays.edit_overlay(hovered_id, false, app);
        }
    }

    overlays.edit_overlay(hit.overlay, true, app);
    let edit_mode = overlays.get_edit_mode();

    let Some(hovered) = overlays.mut_by_id(hit.overlay) else {
        log::warn!("Hit overlay {:?} does not exist", hit.overlay);
        return (None, pending_haptics); // no hit
    };
    pointer = &mut app.input_state.pointers[idx];
    pointer.interaction.hovered_id = Some(hit.overlay);
    hovered.hover_pointers[idx] = true;

    if let Some(primary_pointer) = hovered.primary_pointer {
        if hit.pointer <= primary_pointer {
            hovered.primary_pointer = Some(hit.pointer);
            hit.primary = true;
        }
    } else {
        hovered.primary_pointer = Some(hit.pointer);
        hit.primary = true;
    }

    if let Some(state) = hovered.config.active_state.as_ref() {
        pointer.interaction.should_block_input = state.block_input
            && (hovered.config.name.as_ref() != WATCH_NAME
                || !app.session.config.block_game_input_ignore_watch);

        pointer.interaction.should_block_poses = state.block_input
            && app.session.config.block_poses_on_kbd_interaction
            && hovered.config.category == OverlayCategory::Keyboard
            && pointer.interaction.kbd_block_activated;
    } else {
        pointer.interaction.should_block_input = false;
        pointer.interaction.should_block_poses = false;
    }

    #[cfg(debug_assertions)]
    log::trace!("Hit: {} {:?}", hovered.config.name, hit);

    let hovered_state = hovered.config.active_state.as_mut().unwrap();

    let grab_float = pointer.now.grab_float;
    let grab_start = pointer.now.grab && !pointer.before.grab;

    // oneVR: a hand that grabs the panel the other hand holds resizes it
    if grab_start && let Some(stretch) = hand_stretch(idx, hit.overlay, &app.input_state.pointers) {
        app.input_state.pointers[idx].interaction.grabbed = Some(GrabData {
            grabbed_id: hit.overlay,
            hand_stretch: Some(stretch),
            ..GrabData::default()
        });
        log::debug!("Hand {}: stretches {}", hit.pointer, hovered.config.name);
        return (
            Some((hit, raw_hit)),
            Some(Haptics {
                intensity: 0.25,
                duration: 0.1,
                frequency: 0.1,
            }),
        );
    }

    // grab
    if grab_start && hovered_state.grabbable {
        update_focus(app, hovered.config.input_focus);
        start_grab(StartGrabParams {
            idx,
            id: hit.overlay,
            name: hovered.config.name.clone(),
            editing: hovered.config.editing,
            state: hovered_state,
            app,
            edit_mode,
            grab_float,
        });
        log::debug!("Hand {}: grabbed {}", hit.pointer, hovered.config.name);
        return (
            Some((hit, raw_hit)),
            Some(Haptics {
                intensity: 0.25,
                duration: 0.1,
                frequency: 0.1,
            }),
        );
    }

    handle_scroll(&hit, hovered, app);

    // click / release
    let pointer = &mut app.input_state.pointers[hit.pointer];
    if pointer.now.click && !pointer.before.click {
        pointer.interaction.clicked_id = Some(hit.overlay);
        pointer.interaction.clicked_mode = hit.mode;
        pointer.interaction.click_released = false;
        if hovered.config.category == OverlayCategory::Keyboard {
            pointer.interaction.kbd_block_activated = true;
        }
        // oneVR: clicking a screen or window takes typing back from the dashboard
        if hovered.config.input_focus.is_some() {
            app.onevr.dash_text_focus = false;
        }
        update_focus(app, hovered.config.input_focus);
        hovered.config.backend.on_pointer(app, &hit, true);
    } else if !pointer.now.click && pointer.before.click {
        // send release event to overlay that was originally clicked
        if let Some(clicked_id) = pointer.interaction.clicked_id.take() {
            if let Some(clicked) = overlays.mut_by_id(clicked_id) {
                clicked.config.backend.on_pointer(app, &hit, false);
            }
        } else if !std::mem::take(&mut pointer.interaction.click_released) {
            hovered.config.backend.on_pointer(app, &hit, false);
        }
    }

    (Some((hit, raw_hit)), haptics.or(pending_haptics))
}

/// oneVR: sends the release of the pointer's click, if one is down, to the overlay it pressed
fn release_click<O>(idx: usize, overlays: &mut OverlayWindowManager<O>, app: &mut AppState)
where
    O: Default,
{
    let interaction = &mut app.input_state.pointers[idx].interaction;
    let Some(clicked_id) = interaction.clicked_id.take() else {
        return;
    };
    interaction.click_released = true;
    let hit = PointerHit {
        pointer: idx,
        overlay: clicked_id,
        mode: interaction.clicked_mode,
        ..Default::default()
    };
    if let Some(clicked) = overlays.mut_by_id(clicked_id) {
        log::debug!("Hand {idx}: released the click on {}", clicked.config.name);
        clicked.config.backend.on_pointer(app, &hit, false);
    }
}

fn handle_no_hit<O>(
    pointer_idx: usize,
    hovered_id: Option<OverlayID>,
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
) {
    if let Some(hovered_id) = hovered_id
        && let Some(hovered) = overlays.mut_by_id(hovered_id)
    {
        log::debug!("{} on_left (no hit)", hovered.config.name);
        hovered.config.backend.on_left(app, pointer_idx);
        hovered.hover_pointers[pointer_idx] = false;
        if !hovered.hover_pointers.iter().any(|x| *x) {
            overlays.edit_overlay(hovered_id, false, app);
        }
    }

    let pointer = &mut app.input_state.pointers[pointer_idx];
    pointer.interaction.should_block_input = false;
    pointer.interaction.should_block_poses = false;
    pointer.interaction.kbd_block_activated = false;

    // in case click released while not aiming at anything
    // send release event to overlay that was originally clicked
    if !pointer.now.click
        && pointer.before.click
        && let Some(clicked_id) = pointer.interaction.clicked_id.take()
        && let Some(clicked) = overlays.mut_by_id(clicked_id)
    {
        let hit = PointerHit {
            pointer: pointer.idx,
            overlay: clicked_id,
            mode: pointer.interaction.mode,
            ..Default::default()
        };
        clicked.config.backend.on_pointer(app, &hit, false);
    }
}

fn handle_scroll<O>(hit: &PointerHit, hovered: &mut OverlayWindowData<O>, app: &mut AppState) {
    let pointer = &mut app.input_state.pointers[hit.pointer];
    if pointer.now.scroll_x.abs() <= 0.1 && pointer.now.scroll_y.abs() <= 0.1 {
        return;
    }

    let config = &app.session.config;
    let scroll_factor = 90.0 * app.delta_time;

    let scroll_x = pointer.now.scroll_x
        * scroll_factor
        * config.scroll_speed
        * if config.invert_scroll_direction_x {
            -1.0
        } else {
            1.0
        };
    let scroll_y = pointer.now.scroll_y
        * scroll_factor
        * config.scroll_speed
        * if config.invert_scroll_direction_x {
            -1.0
        } else {
            1.0
        };

    if app.input_state.pointers[1 - hit.pointer]
        .interaction
        .grabbed
        .is_some_and(|x| x.grabbed_id == hit.overlay)
    {
        let can_curve = hovered
            .frame_meta()
            .is_some_and(|e| e.extent[0] >= e.extent[1]);

        // re-borrow
        let hovered_state = hovered.config.active_state.as_mut().unwrap();
        if can_curve {
            let cur = hovered_state.curvature.unwrap_or(0.0);
            let new = scroll_y.mul_add(-0.01, cur).min(0.5);
            if new <= f32::EPSILON {
                hovered_state.curvature = None;
            } else {
                hovered_state.curvature = Some(new);
            }
        } else {
            hovered_state.curvature = None;
        }
    } else {
        hovered.config.backend.on_scroll(
            app,
            hit,
            WheelDelta {
                x: scroll_x,
                y: scroll_y,
            },
        );
    }
}

fn get_nearest_hit<O>(
    pointer_idx: usize,
    overlays: &mut OverlayWindowManager<O>,
    app: &mut AppState,
) -> (Option<(PointerHit, RayHit)>, Option<Haptics>)
where
    O: Default,
{
    let pointer = &mut app.input_state.pointers[pointer_idx];
    if !pointer.tracked {
        return (None, None);
    }

    let ray_origin = pointer.pose;
    let mode = pointer.interaction.mode;
    let edit_mode = overlays.get_edit_mode();

    let mut hits: SmallVec<[RayHit; 8]> = smallvec!();

    for (id, overlay) in overlays.iter() {
        let Some(overlay_state) = overlay.config.active_state.as_ref() else {
            continue;
        };
        if (!overlay_state.interactable || overlay_state.alpha < 0.025) && !edit_mode {
            continue;
        }

        if let Some(hit) = ray_test(
            &ray_origin,
            id,
            &overlay_state.transform,
            overlay_state.curvature.as_ref(),
        ) && hit.dist.is_finite()
        {
            hits.push(hit);
        }
    }

    hits.sort_by(|a, b| a.dist.total_cmp(&b.dist));

    for hit in hits {
        let overlay = overlays.mut_by_id(hit.overlay).unwrap(); // safe because we just got the id from the overlay

        let Some(uv) = overlay
            .config
            .backend
            .as_mut()
            .get_interaction_transform()
            .map(|a| a.transform_point2(hit.local_pos))
        else {
            continue;
        };

        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) && !overlay.config.resizing {
            continue;
        }

        let pointer_hit = PointerHit {
            pointer: pointer_idx,
            overlay: hit.overlay,
            mode,
            primary: false,
            uv,
        };

        let result = overlay.config.backend.on_hover(app, &pointer_hit);
        if result.consume || overlay.config.editing {
            return (Some((pointer_hit, hit)), result.haptics);
        }
    }

    (None, None)
}

struct StartGrabParams<'a> {
    idx: usize,
    id: OverlayID,
    name: Arc<str>,
    editing: bool,
    state: &'a mut OverlayWindowState,
    app: &'a mut AppState,
    edit_mode: bool,
    grab_float: bool,
}

fn start_grab(par: StartGrabParams) {
    let (app, id, state) = (par.app, par.id, par.state);

    let pointer = &mut app.input_state.pointers[par.idx];

    // Grab anchor if:
    // - grabbed overlay is Anchored
    // - not in editmode
    // - not using grab_float
    // - grabbing with one hand. (grabbing with the 2nd hand will grab the individual overlay instead)
    let grab_anchor = !(par.edit_mode
        || par.grab_float
        || app.anchor_grabbed
        || !matches!(state.positioning, Positioning::Anchored)
        || app.session.config.middle_grabs_single
            && pointer.interaction.mode == PointerMode::Middle);

    // oneVR: from the hand to the grabbed panel, also for a set, which follows that panel.
    // From the hand to the anchor, far off, a turn of the wrist swung the set.
    let offset = pointer.pose.inverse() * state.transform;

    app.anchor_grabbed = grab_anchor;

    let hand_depth = pointer
        .hand_tracked
        .then(|| HandDepth::new(&app.input_state.hmd, &pointer.pose, offset.translation));
    pointer.interaction.grabbed = Some(GrabData {
        offset,
        grabbed_id: id,
        grab_anchor,
        hand_depth,
        hand_stretch: None,
        roll: panel_roll(&state.transform).unwrap_or(0.0),
        twist: 0.0,
        facing: (state.transform.translation - app.input_state.hmd.translation).normalize_or_zero(),
        last_hand_roll: hand_roll(&pointer.pose),
        anchor_start: app.anchor,
        panel_in_anchor: app.anchor.inverse() * state.transform,
    });

    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
        OverlaySelector::Id(id),
        Box::new({
            let pos = state.positioning;
            let name = par.name.clone();
            let hands = pointer.hand_tracked;
            move |app, o| {
                let _ = o
                    .backend
                    .notify(
                        app,
                        OverlayEventData::OverlayGrabbed {
                            name,
                            pos,
                            editing: par.editing,
                            hands,
                        },
                    )
                    .inspect_err(|e| log::warn!("Error during Notify OverlayGrabbed: {e:?}"));
            }
        }),
    )));

    // Show anchor
    app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
        OverlaySelector::Name(ANCHOR_NAME.clone()),
        Box::new(|app, o| {
            o.activate(app, true);
        }),
    )));

    if let Some(hand) = pointer.hand()
        && app.session.config.show_grab_help
        && !pointer.handsfree
    {
        let pos = state.positioning;
        let hands = pointer.hand_tracked;
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(GRAB_HELP_NAME.clone()),
            Box::new(move |app, o| {
                let _ = o
                    .backend
                    .notify(
                        app,
                        OverlayEventData::OverlayGrabbed {
                            name: par.name,
                            pos,
                            editing: par.editing,
                            hands,
                        },
                    )
                    .inspect_err(|e| log::warn!("Error during Notify OverlayGrabbed: {e:?}"));

                o.default_state.positioning = Positioning::FollowHand { hand, lerp: 0.1 };
                // oneVR: above a fist, which would hide tips at the hand
                o.default_state.transform.translation = if hands {
                    Vec3A::new(0.0, GRAB_HELP_ABOVE_HAND, 0.0)
                } else {
                    Vec3A::ZERO
                };
                o.default_state.align_to_hmd = true;
                o.activate(app, true);
            }),
        )));
    }
}

fn handle_scale(transform: &mut Affine3A, scroll_y: f32) {
    let cur_scale = transform.x_axis.length();
    if cur_scale < 0.1 && scroll_y > 0.0 {
        return;
    }
    if cur_scale > 20. && scroll_y < 0.0 {
        return;
    }

    transform.matrix3 = transform
        .matrix3
        .mul_scalar(0.025f32.mul_add(-scroll_y, 1.0));
}

#[allow(clippy::too_many_lines)]
fn handle_grabbed<O>(idx: usize, overlay: &mut OverlayWindowData<O>, app: &mut AppState)
where
    O: Default,
{
    let pointer = &mut app.input_state.pointers[idx];
    let Some(grab_data) = pointer.interaction.grabbed.as_mut() else {
        log::error!("Grabbed overlay does not exist");
        return;
    };
    let grab_anchor = grab_data.grab_anchor;

    if let Some(stretch) = grab_data.hand_stretch {
        handle_stretched(idx, stretch, overlay, app);
        return;
    }

    if pointer.now.grab {
        // oneVR: a hand pushes and pulls by its reach, where a controller has its thumbstick
        if let Some(depth) = grab_data.hand_depth
            && app.session.config.allow_sliding
        {
            grab_data.offset.translation = depth.offset(&app.input_state.hmd, &pointer.pose);
            grab_data.offset.translation.z = grab_data.offset.translation.z.min(-0.05);
        }

        let Some(overlay_state) = overlay.config.active_state.as_mut() else {
            // overlay got toggled off while being grabbed. those dastardly users!
            // just wait for them to release the grab
            return;
        };

        let scroll_factor = 90.0 * app.delta_time;

        // oneVR: the head doesn't roll the panel, the hand's twist does. Measured against level,
        // so turning the hand left, right, up or down doesn't twist it.
        let hand_roll = hand_roll(&pointer.pose);
        if let (Some(now), Some(then)) = (hand_roll, grab_data.last_hand_roll) {
            grab_data.twist += short_way(now - then);
        }
        if hand_roll.is_some() {
            grab_data.last_hand_roll = hand_roll;
        }
        let roll = snap_roll(grab_data.roll - grab_data.twist);

        if grab_anchor {
            if pointer.now.click {
                pointer.interaction.mode = PointerMode::Special;
                let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0) * 0.2 + 0.4;
                handle_scale(
                    &mut app.anchor,
                    pointer.now.scroll_y * grab_dist * scroll_factor,
                );
                handle_scale(
                    &mut grab_data.anchor_start,
                    pointer.now.scroll_y * grab_dist * scroll_factor,
                );
                handle_scale(
                    &mut grab_data.offset,
                    pointer.now.scroll_y * grab_dist * scroll_factor,
                );
            } else if app.session.config.allow_sliding && pointer.now.scroll_y.is_finite() {
                // single grab push/pull
                let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0);
                grab_data.offset.translation.z -=
                    pointer.now.scroll_y * scroll_factor * 0.02 * grab_dist;
                grab_data.offset.translation.z = grab_data.offset.translation.z.min(-0.05);
            }
            if pointer.now.click_modifier_right {
                app.anchor = pointer.pose * grab_data.offset * grab_data.panel_in_anchor.inverse();
            } else {
                // oneVR: the set moves with the grabbed panel and turns about it to keep facing
                // the head. Swinging off the hand from the anchor, far in front, a turn of the
                // wrist threw it around.
                app.anchor = carry(
                    &grab_data.anchor_start,
                    grab_data.panel_in_anchor.translation,
                    pointer.pose.transform_point3a(grab_data.offset.translation),
                    app.input_state.hmd.translation,
                    grab_data.facing,
                );
                // oneVR: the set moves, the panel in the hand turns on its own
                if overlay.config.name != *ANCHOR_NAME {
                    let relative = overlay_state
                        .saved_transform
                        .unwrap_or(overlay.config.default_state.transform);
                    let mut world = app.anchor * relative;
                    if set_panel_roll(&mut world, roll) {
                        overlay_state.saved_transform = Some(app.anchor.inverse() * world);
                        overlay_state.transform = world;
                        overlay.config.dirty = true;
                    }
                }
            }
        } else {
            // single grab resize
            if pointer.now.click {
                pointer.interaction.mode = PointerMode::Special;
                let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0) * 0.2 + 0.4;
                handle_scale(
                    &mut overlay_state.transform,
                    pointer.now.scroll_y * grab_dist * scroll_factor,
                );
                handle_scale(
                    &mut grab_data.offset,
                    pointer.now.scroll_y * grab_dist * scroll_factor,
                );
            } else if app.session.config.allow_sliding && pointer.now.scroll_y.is_finite() {
                // single grab push/pull
                let grab_dist = grab_data.offset.translation.length().clamp(0.5, 5.0);
                grab_data.offset.translation.z -=
                    pointer.now.scroll_y * scroll_factor * 0.02 * grab_dist;
                grab_data.offset.translation.z = grab_data.offset.translation.z.min(-0.05);
            }
            if pointer.now.click_modifier_right {
                overlay_state.transform = pointer.pose * grab_data.offset;
            } else {
                let scale = scalar_scale(&overlay_state.transform);
                overlay_state.transform.translation =
                    pointer.pose.transform_point3a(grab_data.offset.translation);
                realign(
                    &mut overlay_state.transform,
                    &app.input_state.hmd,
                    scale,
                    app.session.config.snap_angle_deg,
                );
                set_panel_roll(&mut overlay_state.transform, roll);
            }
            overlay.config.pause_movement = true;
            overlay.config.dirty = true;
        }
    } else {
        // not now.grab
        pointer.interaction.grabbed = None;
        if grab_anchor {
            app.anchor_grabbed = false;
            // oneVR: placed by hand, for this head
            app.anchor_head = app.anchor.inverse() * app.input_state.hmd;
        } else {
            // single grab released
            if &*overlay.config.name == WATCH_NAME {
                // watch special: when dropped, follow the hand that wasn't grabbing
                if let Some(overlay_state) = overlay.config.active_state.as_mut() {
                    let align_to_hmd = overlay_state.align_to_hmd;
                    overlay_state.positioning = match overlay_state.positioning {
                        Positioning::FollowHand { hand, lerp } => match pointer.hand() {
                            Some(LeftRight::Left) => Positioning::FollowHand {
                                hand: LeftRight::Right,
                                lerp,
                            },
                            Some(LeftRight::Right) => Positioning::FollowHand {
                                hand: LeftRight::Left,
                                lerp,
                            },
                            _ => Positioning::FollowHand { hand, lerp },
                        },
                        x => x,
                    };
                    overlay_state.align_to_hmd = align_to_hmd;
                }
            } else if overlay.config.global
                && let Some(active_state) = overlay.config.active_state.as_ref()
            {
                let cur_scale = overlay.config.default_state.transform.x_axis.length();
                let tgt_scale = active_state.transform.x_axis.length();
                let mat = &mut overlay.config.default_state.transform.matrix3;
                *mat = mat.mul_scalar(tgt_scale / cur_scale);
            }
            overlay.config.pause_movement = false;
            if let Some(overlay_state) = overlay.config.active_state.as_mut() {
                window::save_transform(overlay_state, app);
            }
        }

        // Hide anchor
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(ANCHOR_NAME.clone()),
            Box::new(|_app, o| {
                o.deactivate();
            }),
        )));
        app.tasks.enqueue(TaskType::Overlay(OverlayTask::Modify(
            OverlaySelector::Name(GRAB_HELP_NAME.clone()),
            Box::new(|_app, o| {
                o.deactivate();
            }),
        )));
        log::debug!("Hand {}: dropped {}", idx, overlay.config.name);
    }
}

/// oneVR: how far up or down a held set turns, short of overhead, where its heading is lost
const CARRY_MAX_PITCH: f32 = 80.0 * std::f32::consts::PI / 180.0;

/// oneVR: `start` moved so that its point `point` (in its own space) is at `to`, and turned about
/// it left and right and up and down as the way from `head` to it turned from `facing`, so it
/// faces the head as it did. Never rolls.
fn carry(start: &Affine3A, point: Vec3A, to: Vec3A, head: Vec3A, facing: Vec3A) -> Affine3A {
    let yaw = |d: Vec3A| (-d.x).atan2(-d.z);
    let pitch = |d: Vec3A| {
        d.y.clamp(-1.0, 1.0)
            .asin()
            .clamp(-CARRY_MAX_PITCH, CARRY_MAX_PITCH)
    };
    let turn = match ((to - head).try_normalize(), facing.try_normalize()) {
        (Some(now), Some(then)) => {
            Quat::from_rotation_y(yaw(now))
                * Quat::from_rotation_x(pitch(now) - pitch(then))
                * Quat::from_rotation_y(-yaw(then))
        }
        _ => Quat::IDENTITY,
    };
    Affine3A::from_translation(to.into())
        * Affine3A::from_quat(turn)
        * Affine3A::from_translation((-start.transform_point3a(point)).into())
        * *start
}

/// oneVR: a grabbed panel this close to upright snaps to it, so it is easy to level again
const ROLL_SNAP: f32 = 6.0 * std::f32::consts::PI / 180.0;

/// oneVR: a hand pointing this close to straight up or down has no roll to measure
const HAND_ROLL_MIN_LEVEL: f32 = 0.2;

/// oneVR: how far `hand` is rolled about where it points, right-handed, from its right side
/// level, in radians; none when it points about straight up or down
fn hand_roll(hand: &Affine3A) -> Option<f32> {
    let forward = hand.transform_vector3a(Vec3A::NEG_Z).try_normalize()?;
    let level_right = forward.cross(Vec3A::Y);
    if level_right.length() < HAND_ROLL_MIN_LEVEL {
        return None;
    }
    let level_right = level_right.normalize();
    let right = hand.transform_vector3a(Vec3A::X);
    Some(
        level_right
            .cross(right)
            .dot(forward)
            .atan2(level_right.dot(right)),
    )
}

/// oneVR: `angle` the short way round, in [-PI, PI]
fn short_way(angle: f32) -> f32 {
    if angle > std::f32::consts::PI {
        angle - std::f32::consts::TAU
    } else if angle < -std::f32::consts::PI {
        angle + std::f32::consts::TAU
    } else {
        angle
    }
}

/// oneVR: `roll` in [-PI, PI), level when close to it
fn snap_roll(roll: f32) -> f32 {
    let roll =
        (roll + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU) - std::f32::consts::PI;
    if roll.abs() < ROLL_SNAP { 0.0 } else { roll }
}

/// oneVR: how far a panel is turned about its face from upright, counterclockwise as its front
/// sees it. `None` for a panel lying flat, which has no upright.
fn panel_roll(transform: &Affine3A) -> Option<f32> {
    let up = transform.matrix3.inverse() * Vec3A::Y;
    let (x, y) = (up.x, up.y);
    (x.hypot(y) > 0.1 * up.length()).then(|| x.atan2(y))
}

/// oneVR: turns a panel about its face to `roll` from upright. False for a panel lying flat.
fn set_panel_roll(transform: &mut Affine3A, roll: f32) -> bool {
    let Some(current) = panel_roll(transform) else {
        return false;
    };
    transform.matrix3 *= glam::Mat3A::from_rotation_z(roll - current);
    true
}

/// oneVR: the grab-help panel's height over a tracked hand, in its pointer's space
const GRAB_HELP_ABOVE_HAND: f32 = 0.12;

/// oneVR: when the hand `idx` starts a grab on `overlay`, whether it stretches the panel that the
/// other hand holds. Both have to be tracked hands, a controller resizes with its thumbstick.
fn hand_stretch(idx: usize, overlay: OverlayID, pointers: &[Pointer; 2]) -> Option<HandStretch> {
    let (pointer, holder) = (&pointers[idx], &pointers[1 - idx]);
    let held = holder.interaction.grabbed.as_ref()?;
    (pointer.hand_tracked
        && holder.hand_tracked
        && held.grabbed_id == overlay
        && held.hand_stretch.is_none())
    .then(|| HandStretch::new(holder.idx, &pointer.pose, &holder.pose))
}

/// oneVR: resizes the panel the other hand holds by the hands' spread, until either lets go
fn handle_stretched<O>(
    idx: usize,
    mut stretch: HandStretch,
    overlay: &mut OverlayWindowData<O>,
    app: &mut AppState,
) where
    O: Default,
{
    let [left, right] = &mut app.input_state.pointers;
    let (pointer, holder) = if idx == 0 {
        (left, right)
    } else {
        (right, left)
    };
    let holds = holder.idx == stretch.holder;
    let holder_grab = holder
        .interaction
        .grabbed
        .as_mut()
        .filter(|held| holds && held.hand_stretch.is_none());
    let (Some(holder_grab), true) = (holder_grab, pointer.now.grab) else {
        pointer.interaction.grabbed = None;
        log::debug!("Hand {}: stops stretching {}", idx, overlay.config.name);
        return;
    };
    let factor = stretch.update(&pointer.pose, &holder.pose);
    if let Some(grab_data) = pointer.interaction.grabbed.as_mut() {
        grab_data.hand_stretch = Some(stretch);
    }

    let factor = if holder_grab.grab_anchor {
        hand_grab::scale_by(&mut app.anchor, factor)
    } else if let Some(overlay_state) = overlay.config.active_state.as_mut() {
        let factor = hand_grab::scale_by(&mut overlay_state.transform, factor);
        overlay.config.dirty = true;
        factor
    } else {
        // toggled off while held, as in `handle_grabbed`
        return;
    };
    holder_grab.offset.matrix3 = holder_grab.offset.matrix3.mul_scalar(factor);
}

fn ray_test(
    ray_origin: &Affine3A,
    overlay: OverlayID,
    overlay_pose: &Affine3A,
    curvature: Option<&f32>,
) -> Option<RayHit> {
    let (dist, local_pos) = raycast_overlay(ray_origin, overlay_pose, curvature.copied())?;

    if dist < 0.0 {
        // hit is behind us
        return None;
    }

    Some(RayHit {
        overlay,
        global_pos: ray_origin.transform_point3a(Vec3A::NEG_Z * dist),
        local_pos,
        dist,
    })
}

#[cfg(test)]
mod tests {
    use std::f32::consts::FRAC_PI_2;

    use glam::{Affine3A, Quat, Vec3, Vec3A};

    use super::{carry, hand_roll, panel_roll, set_panel_roll, short_way, snap_roll};

    #[test]
    fn hand_roll_is_the_twist_from_level() {
        let roll = |q: Quat| hand_roll(&Affine3A::from_quat(q)).unwrap();
        let twist = Quat::from_axis_angle(Vec3::NEG_Z, 0.5);
        assert!((roll(twist) - 0.5).abs() < 1e-5);
        // pointing down at an angle, turning left or right doesn't roll it
        let down = Quat::from_axis_angle(Vec3::X, -0.8);
        let turned = Quat::from_rotation_y(0.9) * down;
        assert!(roll(down).abs() < 1e-5);
        assert!(roll(turned).abs() < 1e-5);
        assert!((roll(Quat::from_rotation_y(0.9) * down * twist) - 0.5).abs() < 1e-5);
        // pointing straight down has none
        let straight_down = Quat::from_axis_angle(Vec3::X, -std::f32::consts::FRAC_PI_2);
        assert!(hand_roll(&Affine3A::from_quat(straight_down)).is_none());
        assert!((short_way(std::f32::consts::TAU - 0.1) + 0.1).abs() < 1e-5);
    }

    #[test]
    fn carry_keeps_the_set_facing_the_head() {
        let head = Vec3A::new(0.0, 1.6, 0.0);
        let start = Affine3A::from_translation(Vec3::new(0.0, 1.4, -1.3));
        // the keyboard, below and in front of the anchor
        let keyboard = Vec3A::new(0.0, -0.5, 0.6);
        let from = start.transform_point3a(keyboard);
        let facing = (from - head).normalize();
        let looks = |t: &Affine3A, p: Vec3A| {
            (head - t.transform_point3a(p))
                .normalize()
                .dot(t.transform_vector3a(Vec3A::Z).normalize())
        };

        // carried a quarter turn left and up to the head's level, the same distance away
        let to = head + Vec3A::new(-(from - head).length(), 0.0, 0.0);
        let carried = carry(&start, keyboard, to, head, facing);
        assert!(carried.transform_point3a(keyboard).distance(to) < 1e-5);
        // the keyboard keeps its angle to the head, the screen its distance and angle
        assert!((looks(&carried, keyboard) - looks(&start, keyboard)).abs() < 1e-4);
        let distance = |t: &Affine3A| (t.transform_point3a(Vec3A::ZERO) - head).length();
        assert!((distance(&carried) - distance(&start)).abs() < 1e-4);
        assert!((looks(&carried, Vec3A::ZERO) - looks(&start, Vec3A::ZERO)).abs() < 1e-4);
        // no roll
        assert!(carried.transform_vector3a(Vec3A::X).y.abs() < 1e-5);

        // moved straight away from the head: not turned
        let away = head + (from - head) * 1.5;
        let pushed = carry(&start, keyboard, away, head, facing);
        assert!(pushed.matrix3.abs_diff_eq(start.matrix3, 1e-5));
    }

    #[test]
    fn roll_snaps_level_and_wraps() {
        assert!(snap_roll(0.05).abs() < f32::EPSILON);
        assert!((snap_roll(0.5) - 0.5).abs() < 1e-6);
        assert!((snap_roll(std::f32::consts::TAU + 0.5) - 0.5).abs() < 1e-5);
    }

    #[test]
    fn panel_roll_round_trips() {
        let mut panel = Affine3A::from_scale_rotation_translation(
            Vec3::splat(2.0),
            Quat::from_rotation_y(0.3),
            Vec3::new(0.0, 1.5, -1.0),
        );
        assert!(panel_roll(&panel).unwrap().abs() < 1e-5);
        assert!(set_panel_roll(&mut panel, 0.4));
        assert!((panel_roll(&panel).unwrap() - 0.4).abs() < 1e-5);
        assert!((panel.x_axis.length() - 2.0).abs() < 1e-4);
        assert!(set_panel_roll(&mut panel, 0.0));
        assert!(panel_roll(&panel).unwrap().abs() < 1e-5);

        // lying flat has no upright
        let flat = Affine3A::from_rotation_x(FRAC_PI_2);
        assert!(panel_roll(&flat).is_none());
    }
}
