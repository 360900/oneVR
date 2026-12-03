//! Headset settings, which the settings window on the headset used to show.

use std::{cell::RefCell, collections::BTreeMap, marker::PhantomData, rc::Rc};

use onevr_common::{
	headset::{BODY_PARTS, Codec, Config, HeadsetSettings, PostProcessing, Posture, RESTART_KEYS},
	server_config::{Encoder, ServerConfig},
	state::{Link, OneVrRequest, OneVrState},
};
use serde_json::{Value, json};
use wgui::{
	components::{slider::ComponentSlider, tabs::ComponentTabs},
	i18n::Translation,
	layout::WidgetID,
	parser::{Fetchable, ParseDocumentParams, ParserState},
	task::Tasks,
	windowing::context_menu::{self, Blueprint, ContextMenu, TickResult},
};

use crate::{
	frontend::{Frontend, FrontendTask},
	tab::{
		Tab,
		onevr::ui::{self, Text, Ui},
	},
};

const ACTION_PREFIX: &str = "onevr;";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Section {
	Video,
	Streaming,
	PostProcessing,
	Audio,
	Devices,
	Tracking,
	System,
}

impl Section {
	const ALL: [Section; 7] = [
		Section::Video,
		Section::Streaming,
		Section::PostProcessing,
		Section::Audio,
		Section::Devices,
		Section::Tracking,
		Section::System,
	];

	const fn name(self) -> &'static str {
		match self {
			Section::Video => "video",
			Section::Streaming => "streaming",
			Section::PostProcessing => "post_processing",
			Section::Audio => "audio",
			Section::Devices => "devices",
			Section::Tracking => "tracking",
			Section::System => "system",
		}
	}

	fn from_name(name: &str) -> Option<Self> {
		Self::ALL.into_iter().find(|s| s.name() == name)
	}

	const fn title_icon(self) -> (&'static str, &'static str) {
		match self {
			Section::Video => ("ONEVR.HEADSET.VIDEO", "@/dashboard/display.svg"),
			Section::Streaming => ("ONEVR.HEADSET.STREAMING", "@/dashboard/usage.svg"),
			Section::PostProcessing => ("ONEVR.HEADSET.POST_PROCESSING", "@/dashboard/magic_wand.svg"),
			Section::Audio => ("ONEVR.HEADSET.AUDIO", "@/dashboard/microphone.svg"),
			Section::Devices => ("ONEVR.HEADSET.DEVICES", "@/dashboard/controller.svg"),
			Section::Tracking => ("ONEVR.HEADSET.TRACKING", "@/dashboard/person.svg"),
			Section::System => ("ONEVR.HEADSET.SYSTEM", "@/dashboard/options.svg"),
		}
	}
}

type Options = Vec<(Value, Translation)>;

enum Control {
	Toggle {
		get: fn(&Config) -> bool,
		set: fn(bool) -> Value,
	},
	/// Shown in display units, sent in headset units
	Slider {
		range: fn(&HeadsetSettings) -> (f32, f32, f32),
		get: fn(&Config) -> f32,
		set: fn(f32) -> Value,
	},
	Choice {
		/// The settings and whether the server's encoder is Vulkan, which limits some options
		options: fn(&HeadsetSettings, bool) -> Options,
		get: fn(&Config) -> Value,
	},
	BodyParts,
}

struct Setting {
	/// The key in `HeadsetSettings.config`
	key: &'static str,
	label: &'static str,
	section: Section,
	show: fn(&HeadsetSettings) -> bool,
	control: Control,
}

const fn always(_: &HeadsetSettings) -> bool {
	true
}

fn mbit(bps: u32) -> f32 {
	bps as f32 / 1e6
}

fn key(text: &str) -> Translation {
	Translation::from_translation_key(text)
}

/// Codecs the headset decodes. Vulkan can't stream AV1 yet (no image on NVIDIA, device lost on
/// RDNA3.5), so it is left out unless it is already picked; the warning then names it and offers
/// another codec.
fn codec_options(h: &HeadsetSettings, vulkan: bool) -> Options {
	let mut options = vec![(json!(Codec::Automatic.key()), key("ONEVR.HEADSET.AUTOMATIC"))];
	for codec in &h.capabilities.codecs {
		if vulkan && *codec == Codec::Av1 && h.config.codec != Codec::Av1 {
			continue;
		}
		if let Some(name) = codec.display_name() {
			options.push((json!(codec.key()), Translation::from_raw_text(name)));
		}
	}
	options
}

fn post_processing_options(_: &HeadsetSettings, _: bool) -> Options {
	PostProcessing::ALL
		.iter()
		.map(|level| {
			let label = match level {
				PostProcessing::Off => "ONEVR.HEADSET.PP_OFF",
				PostProcessing::Normal => "ONEVR.HEADSET.PP_NORMAL",
				PostProcessing::Quality => "ONEVR.HEADSET.PP_QUALITY",
			};
			(json!(level.key()), key(label))
		})
		.collect()
}

fn toggle(get: fn(&Config) -> bool) -> Control {
	Control::Toggle { get, set: |v| json!(v) }
}

const PRESET_ACTION_PREFIX: &str = "onevr-preset;";

/// Sets resolution, foveation, bitrate and codec at once
struct Preset {
	label: &'static str,
	resolution_scale: f32,
	foveation: f32,
	bitrate_mbit: u32,
}

const PRESETS: [Preset; 5] = [
	Preset {
		label: "ONEVR.HEADSET.PRESET_POTATO",
		resolution_scale: 0.8,
		foveation: 0.7,
		bitrate_mbit: 30,
	},
	Preset {
		label: "ONEVR.HEADSET.PRESET_LOW",
		resolution_scale: 1.0,
		foveation: 0.6,
		bitrate_mbit: 40,
	},
	Preset {
		label: "ONEVR.HEADSET.PRESET_MEDIUM",
		resolution_scale: 1.2,
		foveation: 0.5,
		bitrate_mbit: 50,
	},
	Preset {
		label: "ONEVR.HEADSET.PRESET_HIGH",
		resolution_scale: 1.4,
		foveation: 0.4,
		bitrate_mbit: 80,
	},
	Preset {
		label: "ONEVR.HEADSET.PRESET_ULTRA",
		resolution_scale: 1.5,
		foveation: 0.3,
		bitrate_mbit: 120,
	},
];

impl Preset {
	/// As the headset stores it
	fn values(&self, h: &HeadsetSettings) -> (f32, f32, u32) {
		// eye tracking foveates more for the same look, as the headset's default does
		let eye_gaze = h.capabilities.eye_gaze && h.config.eye_gaze;
		let foveation = if eye_gaze {
			(self.foveation + 0.2).min(0.8)
		} else {
			self.foveation
		};
		let bitrate = (self.bitrate_mbit * 1_000_000).min(h.config.max_bitrate_bps(&h.capabilities));
		(self.resolution_scale, foveation, bitrate)
	}

	fn patch(&self, h: &HeadsetSettings) -> [(&'static str, Value); 4] {
		let (resolution_scale, foveation, bitrate) = self.values(h);
		[
			("resolution_scale", json!(resolution_scale)),
			("foveation", json!(foveation)),
			("bitrate_bps", json!(bitrate)),
			("codec", json!(Codec::Automatic.key())),
		]
	}

	fn matches(&self, h: &HeadsetSettings) -> bool {
		let (resolution_scale, foveation, bitrate) = self.values(h);
		let close = |a: f32, b: f32| (a - b).abs() < 0.005;
		close(h.config.resolution_scale, resolution_scale)
			&& close(h.config.foveation, foveation)
			&& h.config.bitrate_bps == bitrate
			&& h.config.codec == Codec::Automatic
	}
}

fn settings() -> Vec<Setting> {
	use Section::*;
	vec![
		Setting {
			key: "preferred_refresh_rate",
			label: "ONEVR.HEADSET.REFRESH_RATE",
			section: Video,
			show: |h| h.capabilities.refresh_rate_control,
			control: Control::Choice {
				options: |h, _| {
					let mut options = vec![(json!(0.0), key("ONEVR.HEADSET.AUTOMATIC"))];
					for rate in &h.capabilities.refresh_rates {
						options.push((json!(rate), Translation::from_raw_text(format!("{} Hz", rate.round()))));
					}
					options
				},
				get: |c| json!(c.preferred_refresh_rate),
			},
		},
		Setting {
			key: "fps_divider",
			label: "ONEVR.HEADSET.SPACEWARP",
			section: Video,
			show: |h| h.capabilities.spacewarp && h.config.preferred_refresh_rate != 0.0,
			control: Control::Toggle {
				get: |c| c.fps_divider == 2,
				set: |v| json!(if v { 2 } else { 1 }),
			},
		},
		Setting {
			key: "resolution_scale",
			label: "ONEVR.HEADSET.RESOLUTION",
			section: Video,
			show: always,
			control: Control::Slider {
				range: |h| (50.0, if h.config.extended_config { 350.0 } else { 150.0 }, 5.0),
				get: |c| c.resolution_scale * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "fov_horizontal",
			label: "ONEVR.HEADSET.FOV_HORIZONTAL",
			section: Video,
			show: always,
			control: Control::Slider {
				range: |_| (70.0, 100.0, 1.0),
				get: |c| c.fov_horizontal * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "fov_vertical",
			label: "ONEVR.HEADSET.FOV_VERTICAL",
			section: Video,
			show: always,
			control: Control::Slider {
				range: |_| (70.0, 100.0, 1.0),
				get: |c| c.fov_vertical * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "codec",
			label: "ONEVR.HEADSET.CODEC",
			section: Streaming,
			show: always,
			control: Control::Choice {
				options: codec_options,
				get: |c| json!(c.codec.key()),
			},
		},
		Setting {
			key: "foveation",
			label: "ONEVR.HEADSET.FOVEATION",
			section: Streaming,
			show: always,
			control: Control::Slider {
				range: |_| (0.0, 80.0, 5.0),
				get: |c| c.foveation * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "bit_depth",
			label: "ONEVR.HEADSET.TEN_BIT",
			section: Streaming,
			show: |h| h.config.codec != Codec::Automatic && h.capabilities.codecs_10bit.contains(&h.config.codec),
			control: Control::Toggle {
				get: |c| c.bit_depth == 10,
				set: |v| json!(if v { 10 } else { 8 }),
			},
		},
		Setting {
			key: "bitrate_bps",
			label: "ONEVR.HEADSET.BITRATE",
			section: Streaming,
			show: always,
			control: Control::Slider {
				// 5 Mbit/s apart for a VR pointer; the presets and both maximums are on a step
				range: |h| (5.0, mbit(h.config.max_bitrate_bps(&h.capabilities)), 5.0),
				get: |c| mbit(c.bitrate_bps),
				set: |v| json!(v.round() as u64 * 1_000_000),
			},
		},
		Setting {
			key: "foveation_override",
			label: "ONEVR.HEADSET.FOVEATION_OVERRIDE",
			section: Streaming,
			show: always,
			control: toggle(|c| c.foveation_override),
		},
		Setting {
			key: "foveation_pitch",
			label: "ONEVR.HEADSET.FOVEATION_HEIGHT",
			section: Streaming,
			show: |h| h.config.foveation_override,
			control: Control::Slider {
				range: |_| (-45.0, 45.0, 1.0),
				// the angle above eye level, so raising the slider raises the center
				get: |c| c.foveation_pitch.to_degrees(),
				set: |v| json!(v.to_radians()),
			},
		},
		Setting {
			key: "foveation_distance",
			label: "ONEVR.HEADSET.FOVEATION_DISTANCE",
			section: Streaming,
			show: |h| h.config.foveation_override,
			control: Control::Slider {
				range: |_| (0.5, 10.0, 0.1),
				get: |c| c.foveation_distance,
				set: |v| json!(v),
			},
		},
		Setting {
			key: "super_sampling",
			label: "ONEVR.HEADSET.SUPERSAMPLING",
			section: PostProcessing,
			show: |h| h.capabilities.post_processing,
			control: Control::Choice {
				options: post_processing_options,
				get: |c| json!(c.super_sampling.key()),
			},
		},
		Setting {
			key: "sharpening",
			label: "ONEVR.HEADSET.SHARPENING",
			section: PostProcessing,
			show: always,
			control: Control::Slider {
				range: |_| (0.0, 100.0, 5.0),
				get: |c| c.sharpening * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "saturation",
			label: "ONEVR.HEADSET.SATURATION",
			section: PostProcessing,
			show: always,
			control: Control::Slider {
				range: |_| (50.0, 150.0, 5.0),
				get: |c| c.saturation * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "microphone",
			label: "ONEVR.HEADSET.MICROPHONE",
			section: Audio,
			show: always,
			control: toggle(|c| c.microphone),
		},
		Setting {
			key: "mic_unprocessed",
			label: "ONEVR.HEADSET.MIC_UNPROCESSED",
			section: Audio,
			show: |h| h.capabilities.android && h.config.microphone,
			control: toggle(|c| c.mic_unprocessed),
		},
		Setting {
			key: "forward_keyboard",
			label: "ONEVR.HEADSET.FORWARD_KEYBOARD",
			section: Devices,
			show: |h| h.capabilities.keyboard_mouse,
			control: toggle(|c| c.forward_keyboard),
		},
		Setting {
			key: "forward_mouse",
			label: "ONEVR.HEADSET.FORWARD_MOUSE",
			section: Devices,
			show: |h| h.capabilities.keyboard_mouse,
			control: toggle(|c| c.forward_mouse),
		},
		Setting {
			key: "forward_gamepad",
			label: "ONEVR.HEADSET.FORWARD_GAMEPAD",
			section: Devices,
			show: always,
			control: toggle(|c| c.forward_gamepad),
		},
		Setting {
			key: "hand_tracking",
			label: "ONEVR.HEADSET.HAND_TRACKING",
			section: Tracking,
			show: |h| h.capabilities.hand_tracking,
			control: toggle(|c| c.hand_tracking),
		},
		Setting {
			key: "simultaneous_hands",
			label: "ONEVR.HEADSET.SIMULTANEOUS_HANDS",
			section: Tracking,
			show: |h| h.capabilities.simultaneous_hands,
			control: toggle(|c| c.simultaneous_hands),
		},
		Setting {
			key: "eye_gaze",
			label: "ONEVR.HEADSET.EYE_TRACKING",
			section: Tracking,
			show: |h| h.capabilities.eye_gaze,
			control: toggle(|c| c.eye_gaze),
		},
		Setting {
			key: "face_tracking",
			label: "ONEVR.HEADSET.FACE_TRACKING",
			section: Tracking,
			show: |h| h.capabilities.face_tracking,
			control: toggle(|c| c.face_tracking),
		},
		Setting {
			key: "body_tracking",
			label: "ONEVR.HEADSET.BODY_TRACKING",
			section: Tracking,
			show: |h| h.capabilities.body_tracking,
			control: toggle(|c| c.body_tracking),
		},
		Setting {
			key: "body_parts",
			label: "ONEVR.HEADSET.BODY_PARTS",
			section: Tracking,
			// without body tracking the server makes no virtual trackers
			show: |h| h.capabilities.body_tracking && h.config.body_tracking && !h.capabilities.body_parts.is_empty(),
			control: Control::BodyParts,
		},
		Setting {
			key: "posture",
			label: "ONEVR.HEADSET.POSTURE",
			section: Tracking,
			show: always,
			control: Control::Choice {
				options: |_, _| {
					vec![
						(json!(Posture::Standing.key()), key("ONEVR.HEADSET.STANDING")),
						(json!(Posture::Seated.key()), key("ONEVR.HEADSET.SEATED")),
					]
				},
				get: |c| json!(c.posture.key()),
			},
		},
		Setting {
			key: "height_offset",
			label: "ONEVR.HEADSET.HEIGHT",
			section: Tracking,
			show: always,
			control: Control::Slider {
				range: |_| (-30.0, 70.0, 1.0),
				get: |c| c.height_offset * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "extended_config",
			label: "ONEVR.HEADSET.EXTENDED_CONFIG",
			section: System,
			show: always,
			control: toggle(|c| c.extended_config),
		},
		Setting {
			key: "high_power_mode",
			label: "ONEVR.HEADSET.HIGH_POWER",
			section: System,
			show: |h| h.capabilities.high_power_mode,
			control: toggle(|c| c.high_power_mode),
		},
		Setting {
			key: "passthrough_boundary",
			label: "ONEVR.HEADSET.BOUNDARY",
			section: System,
			show: |h| h.capabilities.passthrough_boundary,
			control: toggle(|c| c.passthrough_boundary),
		},
		Setting {
			key: "see_through",
			label: "ONEVR.HEADSET.SEE_THROUGH",
			section: System,
			show: |h| h.capabilities.see_through,
			control: Control::Slider {
				range: |_| (0.0, 80.0, 5.0),
				get: |c| c.see_through * 100.0,
				set: |v| json!(v / 100.0),
			},
		},
		Setting {
			key: "usb_network",
			label: "ONEVR.HEADSET.USB_NETWORK",
			section: System,
			show: |h| h.capabilities.usb_network,
			control: toggle(|c| c.usb_network),
		},
	]
}

#[derive(Clone)]
enum Task {
	SetSection(Section),
	Edit {
		key: &'static str,
		value: Value,
	},
	OpenMenu(context_menu::Position, Vec<context_menu::Cell>),
	/// Index in PRESETS
	Preset(usize),
	RestartSession,
	/// A page, as [`Frontend::onevr_open`] takes it
	Open(&'static str),
}

thread_local! {
	/// Section to open first, for uidev (`ONEVR_PAGE=headset:streaming`)
	pub(crate) static INITIAL_SECTION: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn section_name(name: &str) -> Option<&'static str> {
	Section::from_name(name).map(Section::name)
}

/// What the section shows. It is built again only when this changes, as a rebuild for a toast or
/// another page's change could land between a control's press and release.
#[derive(Default, PartialEq)]
struct Shown {
	link: Link,
	/// Start oneVR or Pair headset starts oneVR, which changes no state
	starting: bool,
	headset: Option<HeadsetSettings>,
	/// The server's setting, for the note on Devices
	hid_forwarding: bool,
	/// The server encodes with Vulkan, which can't stream AV1 yet
	vulkan: bool,
}

impl Shown {
	fn new(state: Option<&OneVrState>, starting: bool) -> Self {
		state.map_or_else(
			|| Self {
				starting,
				..Self::default()
			},
			|s| Self {
				link: s.link,
				starting,
				// each answer has a new request_id, also one that changed nothing
				headset: s.headset.clone().map(|h| HeadsetSettings { request_id: 0, ..h }),
				hid_forwarding: s.server_config.get("hid-forwarding").and_then(Value::as_bool) == Some(true),
				vulkan: ServerConfig(s.server_config.clone()).encoder() == Encoder::Named("vulkan".into()),
			},
		)
	}
}

pub struct TabOneVrHeadset<T> {
	state: ParserState,
	widgets: Option<ParserState>,
	tasks: Tasks<Task>,
	id_content: WidgetID,
	section: Section,
	/// OneVrState generation last compared with `shown`, None to compare again
	rendered: Option<u64>,
	/// None to build the section again
	shown: Option<Shown>,
	/// oneVR starts, from the interface
	starting: bool,
	pending: BTreeMap<&'static str, Value>,
	/// The sliders shown, to leave one alone while it is dragged
	sliders: Vec<Rc<ComponentSlider>>,
	context_menu: ContextMenu,
	marker: PhantomData<T>,
}

impl<T: 'static> Tab<T> for TabOneVrHeadset<T> {
	fn update(&mut self, frontend: &mut Frontend<T>, _time_ms: u32, data: &mut T) -> anyhow::Result<()> {
		for task in self.tasks.drain() {
			match task {
				Task::SetSection(section) => {
					self.section = section;
					super::set_section(section.name());
					self.rendered = None;
					self.shown = None;
				}
				Task::Edit { key, value } => {
					self.pending.insert(key, value);
				}
				Task::OpenMenu(position, cells) => self.context_menu.open(context_menu::OpenParams {
					on_custom_attribs: None,
					position,
					blueprint: Blueprint::Cells(Rc::new(cells)),
				}),
				Task::Preset(index) => {
					if let Some(h) = frontend.interface.onevr_state(data).and_then(|s| s.headset.clone()) {
						self.pending.extend(PRESETS[index].patch(&h));
					}
				}
				Task::RestartSession => frontend.onevr_confirm("ONEVR.RESTART_SESSION_CONFIRM", OneVrRequest::RestartSession),
				Task::Open(page) => frontend.onevr_open(page),
			}
		}

		// A slider is sent once released, and not rebuilt under the pointer while held
		let dragging = self.sliders.iter().any(|s| s.is_dragging());
		let sent = !dragging && self.send(frontend);

		if let TickResult::Action(context_menu::Action::Named(name)) =
			self.context_menu.tick(&mut frontend.layout, &mut self.state)?
		{
			if let Some(index) = name
				.strip_prefix(PRESET_ACTION_PREFIX)
				.and_then(|i| i.parse::<usize>().ok())
				.filter(|i| *i < PRESETS.len())
			{
				self.tasks.push(Task::Preset(index));
			} else if let Some((key, value)) = parse_action(&name) {
				self.tasks.push(Task::Edit { key, value });
			}
		}

		// Show the headset's answer once it answered every change sent, or a section just opened,
		// unless the user is still moving a slider. A change sent now reaches the link next update.
		let (generation, answered) = frontend
			.interface
			.onevr_state(data)
			.map_or((0, true), |s| (s.generation, s.headset_requests == 0));
		// oneVR starting changes no state, nor a start that failed
		let starting = frontend.interface.onevr_starting();
		if self.starting != starting {
			self.starting = starting;
			self.rendered = None;
		}
		let show = self.rendered.is_none() || (answered && !sent && self.rendered != Some(generation));
		if !dragging && self.pending.is_empty() && show {
			self.rendered = Some(generation);
			let shown = Shown::new(frontend.interface.onevr_state(data), self.starting);
			if self.shown.as_ref() != Some(&shown) {
				self.render(frontend, &shown)?;
				self.shown = Some(shown);
			}
		}
		Ok(())
	}
}

fn parse_action(name: &str) -> Option<(&'static str, Value)> {
	let (key, value) = name.strip_prefix(ACTION_PREFIX)?.split_once(';')?;
	let key = settings().iter().find(|s| s.key == key)?.key;
	Some((key, serde_json::from_str(value).ok()?))
}

impl<T: 'static> TabOneVrHeadset<T> {
	pub fn new(frontend: &mut Frontend<T>, parent: WidgetID, _data: &mut T) -> anyhow::Result<Self> {
		let state = wgui::parser::parse_from_assets(
			&ParseDocumentParams::builtin("gui/onevr/headset.xml"),
			&mut frontend.layout,
			parent,
		)?;
		let id_content = state.get_widget_id("content")?;
		let tasks = Tasks::new();
		let section = INITIAL_SECTION
			.take()
			.and_then(Section::from_name)
			.unwrap_or(Section::Video);
		super::set_section(section.name());

		let tabs = state.fetch_component_as::<ComponentTabs>("tabs")?;
		if section != Section::Video {
			let mut common = frontend.layout.common();
			for s in Section::ALL {
				if let Some(button) = tabs.get_tab_button(s.name()) {
					button.set_sticky_state(&mut common, s == section);
				}
			}
		}
		tabs.on_select({
			let tasks = tasks.clone();
			Rc::new(move |_common, e| {
				if let Some(section) = Section::from_name(&e.name) {
					tasks.push(Task::SetSection(section));
				}
				Ok(())
			})
		});

		Ok(Self {
			state,
			widgets: None,
			tasks,
			id_content,
			section,
			rendered: None,
			shown: None,
			starting: false,
			pending: BTreeMap::new(),
			sliders: Vec::new(),
			context_menu: ContextMenu::default(),
			marker: PhantomData,
		})
	}

	/// Sends the changes made, false if there were none
	fn send(&mut self, frontend: &mut Frontend<T>) -> bool {
		if self.pending.is_empty() {
			return false;
		}
		// the answer is shown even if it matches what was shown before: a control shows the value
		// picked, which the headset may have refused or clamped
		self.shown = None;
		let patch = std::mem::take(&mut self.pending)
			.into_iter()
			.map(|(k, v)| (k.to_string(), v))
			.collect();
		frontend
			.tasks
			.push(FrontendTask::OneVr(OneVrRequest::SetHeadsetSettings(Value::Object(
				patch,
			))));
		true
	}

	fn render(&mut self, frontend: &mut Frontend<T>, shown: &Shown) -> anyhow::Result<()> {
		let desktop = frontend.interface.onevr_desktop();

		frontend.layout.remove_children(self.id_content);
		let mut widgets = wgui::parser::parse_from_assets(&ui::DOC_PARAMS, &mut frontend.layout, self.id_content)?;
		let mut ui = Ui::new(&mut frontend.layout, &mut widgets);
		let parent = self.id_content;
		self.sliders.clear();

		// the server keeps the settings, even of a headset that connected before: it has to run
		if shown.link != Link::Online {
			let tasks = frontend.tasks.clone();
			ui.not_running(parent, shown.link, desktop, shown.starting, move || {
				tasks.push(FrontendTask::OneVrStartServer);
			})?;
			self.widgets = Some(widgets);
			return Ok(());
		}

		let Some(h) = &shown.headset else {
			// the server remembers a headset's settings once it connected
			let message = if desktop {
				"ONEVR.HEADSET.CONNECT_ONCE"
			} else {
				"ONEVR.HEADSET.NOT_CONNECTED"
			};
			ui.banner(parent, message, "warning")?;
			self.widgets = Some(widgets);
			return Ok(());
		};

		if h.offline {
			ui.banner(parent, "ONEVR.HEADSET.OFFLINE", "accent")?;
		} else if h.restart_required {
			let tasks = self.tasks.clone();
			ui.restart_banner(parent, move || tasks.push(Task::RestartSession))?;
		}
		let all = settings();
		let visible: Vec<&Setting> = all
			.iter()
			.filter(|s| s.section == self.section && (s.show)(h))
			.collect();
		// only on the section of a refused feature, whose setting is marked
		if !h.offline && visible.iter().any(|s| h.permission_denied.iter().any(|k| k == s.key)) {
			ui.banner(parent, "ONEVR.HEADSET.PERMISSION_DENIED", "danger")?;
		}
		if self.section == Section::Streaming && shown.vulkan && h.config.codec == Codec::Av1 {
			ui.banner(parent, "ONEVR.HEADSET.CODEC_VULKAN", "danger")?;
		}

		let (title, icon) = self.section.title_icon();
		let group = ui.group(parent, title, icon)?;
		if self.section == Section::Video {
			mount_presets(&mut ui, group, h, &self.tasks)?;
		}
		// the risky settings go last, under a note that applies to them only
		let (advanced, normal): (Vec<&Setting>, Vec<&Setting>) = visible.into_iter().partition(|s| setting_advanced(s.key));
		for setting in normal {
			mount(&mut ui, group, setting, h, shown.vulkan, &self.tasks, &mut self.sliders)?;
		}
		if !advanced.is_empty() {
			let row = ui.row(group)?;
			ui.badge(row, "ONEVR.HEADSET.ADVANCED", "danger")?;
			ui.muted(row, Text::Key("ONEVR.HEADSET.ADVANCED_NOTE"))?;
			for setting in advanced {
				mount(&mut ui, group, setting, h, shown.vulkan, &self.tasks, &mut self.sliders)?;
			}
		}
		if self.section == Section::Devices && !h.server_input_forwarding {
			mount_forwarding_note(&mut ui, group, h, shown.hid_forwarding, &self.tasks)?;
		}

		self.widgets = Some(widgets);
		Ok(())
	}
}

fn mount_presets(ui: &mut Ui, parent: WidgetID, h: &HeadsetSettings, tasks: &Tasks<Task>) -> anyhow::Result<()> {
	let row = ui.row(parent)?;
	let current = PRESETS
		.iter()
		.find(|p| p.matches(h))
		.map_or("ONEVR.HEADSET.PRESET_CUSTOM", |p| p.label);
	let cells = PRESETS
		.iter()
		.enumerate()
		.map(|(i, p)| ui::menu_cell(format!("{PRESET_ACTION_PREFIX}{i}"), key(p.label)))
		.collect();
	let tasks = tasks.clone();
	ui.dropdown(
		row,
		"ONEVR.HEADSET.PRESET",
		key(current),
		cells,
		move |position, cells| {
			tasks.push(Task::OpenMenu(position, cells));
		},
	)?;
	if !h.offline {
		ui.badge(row, "ONEVR.APPLIES_AFTER_RESTART", "accent")?;
	}
	Ok(())
}

/// Why the server takes no forwarded devices, with a button towards the fix. A session reads the
/// server's setting when it starts, and opening /dev/uinput can fail.
fn mount_forwarding_note(
	ui: &mut Ui,
	parent: WidgetID,
	h: &HeadsetSettings,
	hid_forwarding: bool,
	tasks: &Tasks<Task>,
) -> anyhow::Result<()> {
	let (message, button, icon, task) = if !hid_forwarding {
		(
			"ONEVR.HEADSET.NO_INPUT_FORWARDING",
			"ONEVR.PC.SERVER",
			"@/dashboard/cpu.svg",
			Task::Open("pc:server"),
		)
	} else if !h.offline {
		(
			"ONEVR.HEADSET.INPUT_FORWARDING_UNAVAILABLE",
			"ONEVR.RESTART_SESSION",
			"@/dashboard/refresh.svg",
			Task::RestartSession,
		)
	} else {
		// the next session reads the setting
		return Ok(());
	};
	// the button goes under a note too long to share its line
	let row = ui.wrap_row(parent)?;
	let column = ui.column(row)?;
	ui.muted(column, Text::Key(message))?;
	let tasks = tasks.clone();
	ui.button(row, Text::Key(button), icon, move || tasks.push(task.clone()))?;
	Ok(())
}

fn mount(
	ui: &mut Ui,
	parent: WidgetID,
	setting: &Setting,
	h: &HeadsetSettings,
	vulkan: bool,
	tasks: &Tasks<Task>,
	sliders: &mut Vec<Rc<ComponentSlider>>,
) -> anyhow::Result<()> {
	let row = ui.row(parent)?;
	let key = setting.key;
	// turning a feature on can ask for an Android permission on the headset, which reports the
	// feature off until the prompt is answered
	let waiting = !h.offline && h.permission_pending.iter().any(|k| k == key);
	let refused = !h.offline && h.permission_denied.iter().any(|k| k == key);
	// offline, everything applies when the headset connects
	let badge = if h.offline {
		h.pending.get(key).map(|_| ("ONEVR.HEADSET.PENDING", "accent"))
	} else if waiting {
		Some(("ONEVR.HEADSET.PERMISSION_WAITING", "accent"))
	} else if refused {
		Some(("ONEVR.HEADSET.PERMISSION_REFUSED", "danger"))
	} else if RESTART_KEYS.contains(&key) {
		Some(("ONEVR.APPLIES_AFTER_RESTART", "accent"))
	} else {
		None
	};
	// a slider shows the restart badge next to its own label
	let mut badge_consumed = false;
	match &setting.control {
		Control::Toggle { get, set } => {
			let (tasks, set) = (tasks.clone(), *set);
			// a feature waiting for its permission shows the value picked, as offline changes do
			ui.toggle(row, Text::Key(setting.label), get(&h.config) || waiting, move |v| {
				tasks.push(Task::Edit { key, value: set(v) });
			})?;
		}
		Control::Slider { range, get, set } => {
			let (tasks, set) = (tasks.clone(), *set);
			let slider = ui.slider(row, setting.label, badge, range(h), get(&h.config), move |v| {
				tasks.push(Task::Edit { key, value: set(v) });
			})?;
			if let Some(below) = setting_danger_below(key) {
				slider.set_danger_below(&mut ui.layout.common(), below);
			}
			sliders.push(slider);
			badge_consumed = true;
		}
		Control::Choice { options, get } => {
			let current = get(&h.config);
			let options = options(h, vulkan);
			let current_text = options
				.iter()
				.find(|(value, _)| *value == current)
				.map_or_else(|| Translation::from_raw_text(current.to_string()), |(_, t)| t.clone());
			let cells = options
				.into_iter()
				.map(|(value, title)| ui::menu_cell(format!("{ACTION_PREFIX}{key};{value}"), title))
				.collect();
			let tasks = tasks.clone();
			ui.dropdown(row, setting.label, current_text, cells, move |position, cells| {
				tasks.push(Task::OpenMenu(position, cells));
			})?;
		}
		Control::BodyParts => {
			let column = ui.column(row)?;
			ui.text(column, Text::Key(setting.label))?;
			let selected = Rc::new(RefCell::new(h.config.body_parts.clone()));
			let parts = ui.wrap_row(column)?;
			for part in BODY_PARTS
				.iter()
				.filter(|p| h.capabilities.body_parts.iter().any(|c| c == *p))
			{
				let (tasks, selected) = (tasks.clone(), selected.clone());
				let label = format!("ONEVR.HEADSET.BODY.{}", part.to_uppercase());
				let checked = selected.borrow().iter().any(|p| p == part);
				ui.toggle(parts, Text::Key(&label), checked, move |on| {
					let mut list = selected.borrow_mut();
					list.retain(|p| p != part);
					if on {
						list.push((*part).to_string());
					}
					tasks.push(Task::Edit {
						key,
						value: json!(*list),
					});
				})?;
			}
		}
	}
	if !badge_consumed && let Some((translation, color)) = badge {
		ui.badge(row, translation, color)?;
	}
	if let Some(description) = setting_description(key, h) {
		ui.muted(parent, Text::Key(description))?;
	}
	Ok(())
}

/// Settings that can break the stream or drain the battery, listed last in their section
/// under an Advanced note
fn setting_advanced(key: &str) -> bool {
	matches!(key, "extended_config" | "high_power_mode")
}

/// Below this a slider turns red: it goes there, but past what the stream is made for
fn setting_danger_below(key: &str) -> Option<f32> {
	match key {
		"foveation" => Some(30.0),
		_ => None,
	}
}

/// A one-line explanation shown under a setting whose name is not self-explanatory, or that
/// other settings hold back
fn setting_description(key: &str, h: &HeadsetSettings) -> Option<&'static str> {
	match key {
		"extended_config" => Some("ONEVR.HEADSET.EXTENDED_CONFIG_DESC"),
		"high_power_mode" => Some("ONEVR.HEADSET.HIGH_POWER_DESC"),
		// headsets offer it whether or not they track the body, and SlimeVR users turned it on
		// (WiVRn #713)
		"body_tracking" => Some("ONEVR.HEADSET.BODY_TRACKING_DESC"),
		// the headset pauses it while it tracks the body: Meta's body tracking doesn't work alongside it
		"simultaneous_hands" if h.capabilities.body_tracking && h.config.body_tracking => {
			Some("ONEVR.HEADSET.SIMULTANEOUS_HANDS_DESC")
		}
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use onevr_common::emulator::EXAMPLE;

	use super::*;

	#[test]
	fn vulkan_hides_av1() {
		let mut h = HeadsetSettings::default();
		h.capabilities.codecs = vec![Codec::H264, Codec::H265, Codec::Av1];
		let av1 = json!(Codec::Av1.key());
		let options = |h: &HeadsetSettings, vulkan| {
			codec_options(h, vulkan)
				.into_iter()
				.map(|(value, _)| value)
				.collect::<Vec<_>>()
		};
		assert!(options(&h, false).contains(&av1));
		assert!(!options(&h, true).contains(&av1));
		// automatic is left to the server, which skips AV1 for Vulkan
		assert!(options(&h, true).contains(&json!(Codec::Automatic.key())));
		// one already picked stays visible, so the warning names it
		h.config.codec = Codec::Av1;
		assert!(options(&h, true).contains(&av1));
	}

	// The server refuses a whole change over a key it doesn't know, as InvalidSettings
	#[test]
	fn server_knows_every_key() {
		let example: Value = serde_json::from_str(EXAMPLE).unwrap();
		let config = example["HeadsetSettings"]["config"].as_object().unwrap();
		let presets = PRESETS
			.iter()
			.flat_map(|p| p.patch(&HeadsetSettings::default()))
			.map(|(key, _)| key);
		for key in settings().iter().map(|s| s.key).chain(presets) {
			assert!(config.contains_key(key), "server does not report {key}");
		}
	}
}
