use std::rc::Rc;

use wgui::{
	assets::AssetPathRef,
	color::{WguiColor, WguiColorName},
	components::{
		self,
		button::ComponentButton,
		tooltip::{TooltipInfo, TooltipSide},
	},
	drawing,
	globals::WguiGlobals,
	i18n::Translation,
	layout::{Layout, WidgetID},
	renderer_vk::text::{FontWeight, HorizontalAlign, TextStyle, WguiTextShadow, custom_glyph::CustomGlyphData},
	taffy::{
		self, AlignItems, AlignSelf, JustifyContent, JustifySelf,
		prelude::{auto, length, percent},
	},
	widget::{
		ConstructEssentials,
		div::WidgetDiv,
		image::{WidgetImage, WidgetImageParams},
		label::{WidgetLabel, WidgetLabelParams},
		util::WLength,
	},
};
use wlx_common::async_executor::AsyncExecutor;

use crate::util::{
	cached_fetcher::{self, CoverArt},
	steam_utils::{self, AppID},
	wgui_simple,
};

pub struct ViewCommon {
	img_placeholder: Option<CustomGlyphData>,
	globals: WguiGlobals,
}

pub struct Params<'a, 'b> {
	pub ess: &'a mut ConstructEssentials<'b>,
	pub executor: &'a AsyncExecutor,
	pub manifest: &'a steam_utils::AppManifest,
	pub scale: f32,
	pub on_loaded: Box<dyn FnOnce(CoverArt)>,
}

pub struct View {
	pub button: Rc<ComponentButton>,
	id_image_parent: WidgetID,
	app_name: String,
	app_id: AppID,
}

// oneVR: oneDesign, no shine or shade over the art, an accent ring on hover
const BORDER_COLOR_DEFAULT: WguiColor = WguiColorName::Accent.to_wgui_color().with_alpha(0.0);
const BORDER_COLOR_HOVERED: WguiColor = WguiColorName::Accent.to_wgui_color();

const GAME_COVER_SIZE_X: f32 = 140.0;
const GAME_COVER_SIZE_Y: f32 = 210.0;

impl View {
	async fn request_cover_image(manifest: steam_utils::AppManifest, on_loaded: Box<dyn FnOnce(CoverArt)>) {
		let cover_art = match cached_fetcher::request_cover_art(manifest.app_id.clone()).await {
			Ok(cover_art) => cover_art,
			Err(e) => {
				log::error!("request_cover_image failed: {:?}", e);
				// oneVR: the placeholder instead of a spinner that never stops
				CoverArt {
					compressed_image_data: Vec::new(),
				}
			}
		};

		on_loaded(cover_art)
	}

	fn mount_image(&self, layout: &mut Layout, glyph: &CustomGlyphData) -> anyhow::Result<()> {
		let image = WidgetImage::create(WidgetImageParams {
			round: WLength::Units(10.0),
			glyph_data: Some(glyph.clone()),
			..Default::default()
		});

		let (a, _) = layout.add_child(
			self.id_image_parent,
			image,
			taffy::Style {
				size: taffy::Size {
					width: percent(1.0_f32),
					height: percent(1.0_f32),
				},
				..Default::default()
			},
		)?;
		a.widget.state().flags.new_pass = true;

		Ok(())
	}

	fn mount_placeholder_text(&self, layout: &mut Layout, parent: WidgetID, text: &str) -> anyhow::Result<()> {
		let label = WidgetLabel::create(
			&mut layout.state,
			WidgetLabelParams {
				content: Translation::from_raw_text(text),
				style: TextStyle {
					weight: Some(FontWeight::Bold),
					color: Some(drawing::Color::new(1.0, 1.0, 1.0, 1.0).into()),
					wrap: true,
					size: Some(16.0),
					align: Some(HorizontalAlign::Center),
					shadow: Some(WguiTextShadow {
						color: drawing::Color::new(0.0, 0.0, 0.0, 1.0).into(),
						..Default::default()
					}),
					..Default::default()
				},
				..Default::default()
			},
		);

		layout.add_child(
			parent,
			label,
			taffy::Style {
				position: taffy::Position::Absolute,
				align_self: Some(AlignSelf::BASELINE),
				justify_self: Some(JustifySelf::CENTER),
				margin: taffy::Rect {
					top: length(32.0_f32),
					bottom: auto(),
					left: auto(),
					right: auto(),
				},
				..Default::default()
			},
		)?;
		Ok(())
	}

	// oneVR: returns the decoded cover, None for the placeholder, so a caller can keep it and
	// mount it again with set_glyph
	pub fn set_cover_art(
		&mut self,
		view_common: &mut ViewCommon,
		layout: &mut Layout,
		cover_art: &CoverArt,
	) -> anyhow::Result<Option<CustomGlyphData>> {
		// oneVR: clear the loading spinner and any image already mounted, so a cover applied
		// more than once never stacks two images side by side
		layout.remove_children(self.id_image_parent);

		if !cover_art.compressed_image_data.is_empty() {
			// mount image
			let path = format!("app:{:?}", self.app_id);
			match CustomGlyphData::from_bytes_raster(&view_common.globals, &path, &cover_art.compressed_image_data) {
				Ok(glyph) => {
					self.mount_image(layout, &glyph)?;
					return Ok(Some(glyph));
				}
				// oneVR: the placeholder below instead of an empty frame
				Err(e) => log::warn!("failed to decode cover art image: {:?}", e),
			}
		}

		// mount placeholder
		let img = view_common.get_placeholder_image()?.clone();
		self.mount_image(layout, &img)?;
		self.mount_placeholder_text(layout, self.id_image_parent, &self.app_name)?;

		Ok(None)
	}

	// oneVR: mounts a cover set_cover_art returned, without decoding it again
	pub fn set_glyph(&mut self, layout: &mut Layout, glyph: &CustomGlyphData) -> anyhow::Result<()> {
		layout.remove_children(self.id_image_parent);
		self.mount_image(layout, glyph)
	}

	pub fn new(params: Params) -> anyhow::Result<Self> {
		// oneVR: split, mount builds the widgets
		let view = Self::mount(params.ess, params.manifest, params.scale)?;

		// request cover image data from the internet or disk cache
		params
			.executor
			.spawn(View::request_cover_image(
				params.manifest.clone(),
				Box::new(params.on_loaded),
			))
			.detach();

		Ok(view)
	}

	// oneVR: new without the request, for a caller that loads and keeps the covers itself
	pub fn mount(ess: &mut ConstructEssentials, manifest: &steam_utils::AppManifest, scale: f32) -> anyhow::Result<Self> {
		let (widget_button, button) = components::button::construct(
			ess,
			components::button::Params {
				color: Some(drawing::Color::new(1.0, 1.0, 1.0, 0.0).into()),
				hover_color: Some(drawing::Color::new(1.0, 1.0, 1.0, 0.0).into()),
				border_color: Some(BORDER_COLOR_DEFAULT),
				hover_border_color: Some(BORDER_COLOR_HOVERED),
				round: WLength::Units(12.0),
				border: 2.0,
				tooltip: Some(TooltipInfo {
					side: TooltipSide::Bottom,
					text: Translation::from_raw_text(manifest.name.as_str()),
				}),
				style: taffy::Style {
					position: taffy::Position::Relative,
					align_items: Some(AlignItems::CENTER),
					justify_content: Some(JustifyContent::CENTER),
					size: taffy::Size {
						width: length(GAME_COVER_SIZE_X * scale),
						height: length(GAME_COVER_SIZE_Y * scale),
					},
					..Default::default()
				},
				..Default::default()
			},
		)?;

		let (image_parent, _) = ess.layout.add_child(
			widget_button.id,
			WidgetDiv::create(),
			taffy::Style {
				position: taffy::Position::Absolute,
				size: taffy::Size {
					width: percent(1.0_f32),
					height: percent(1.0_f32),
				},
				padding: taffy::Rect::length(2.0_f32),
				align_items: Some(AlignItems::CENTER),
				justify_content: Some(JustifyContent::CENTER),
				..Default::default()
			},
		)?;

		// oneVR: the loading spinner lives in image_parent and is cleared when the cover arrives
		wgui_simple::create_loading(wgui_simple::CreateLoadingParams {
			layout: ess.layout,
			parent_id: image_parent.id,
			with_text: false,
		})?;

		Ok(View {
			button,
			id_image_parent: image_parent.id,
			app_name: manifest.name.clone(),
			app_id: manifest.app_id.clone(),
		})
	}
}

impl ViewCommon {
	pub fn new(globals: WguiGlobals) -> Self {
		Self {
			globals,
			img_placeholder: None,
		}
	}

	fn get_placeholder_image(&mut self) -> anyhow::Result<&CustomGlyphData> {
		if self.img_placeholder.is_none() {
			let c = CustomGlyphData::from_assets(&self.globals, AssetPathRef::BuiltIn("dashboard/placeholder_cover.png"))?;
			self.img_placeholder = Some(c);
		}

		Ok(self.img_placeholder.as_ref().unwrap()) // safe
	}
}
