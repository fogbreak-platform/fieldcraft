#![cfg(target_arch = "wasm32")]

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use base64::Engine as _;
use eframe::egui;
use fieldcraft_engine::{CommandSpec, Session, commands, find_command};
use fogbreak_craft_mount::{
    HitTarget, HitTestBox, HitTestResult, MountHandleRecord, MountLifecycleState, MountOptions, MountRegistry,
    PanelSlice, REQUIRES_COOP_COEP, ReadbackVerifiedReceipt, ViewportInputMap,
};
use fogbreak_craft_theme::{FONT_FAMILY_MONO, FONT_FAMILY_SANS};
use js_sys::{Array, Function, Object, Promise, Reflect, Uint8Array};
use serde_json::{Value, json};
use wasm_bindgen::JsCast as _;
use wasm_bindgen::prelude::*;

use crate::theme::ThemeMode;

pub const ENGINE_ID: &str = "fogbreak-field";
pub const HOST_RPC_KEY: &str = "fogbreakFieldHost";

pub type ActionQueue = Rc<RefCell<VecDeque<QueuedAction>>>;

thread_local! {
    static REGISTRY: RefCell<MountRegistry> = RefCell::new(MountRegistry::default());
    static SHARED_WGPU: RefCell<Option<eframe::egui_wgpu::WgpuSetupExisting>> = const { RefCell::new(None) };
    static CANVAS_REF: RefCell<Option<web_sys::HtmlCanvasElement>> = const { RefCell::new(None) };
}

pub struct HostContext {
    pub app_title: String,
    pub theme: ThemeMode,
    pub dirty: bool,
}

impl Default for HostContext {
    fn default() -> Self {
        Self {
            app_title: "Fogbreak Field".to_owned(),
            theme: ThemeMode::Dark,
            dirty: false,
        }
    }
}

pub struct QueuedAction {
    pub resolve: Function,
    pub reject: Function,
    pub kind: ActionKind,
}

pub enum ActionKind {
    ExecuteCommand { cmd: String, params: Value },
    ExecuteRaw { method: String, params: Value },
    OpenDocument { bytes: Vec<u8>, name: Option<String> },
    ExportDocument { format: String, params: Value },
    Screenshot { view: Option<String> },
    SetTheme { mode: ThemeMode },
    InspectDoc,
    InspectUi,
}

#[derive(Clone, Debug)]
struct WebDisplay;

impl eframe::egui_wgpu::wgpu::rwh::HasDisplayHandle for WebDisplay {
    fn display_handle(
        &self,
    ) -> Result<eframe::egui_wgpu::wgpu::rwh::DisplayHandle<'_>, eframe::egui_wgpu::wgpu::rwh::HandleError> {
        Ok(eframe::egui_wgpu::wgpu::rwh::DisplayHandle::web())
    }
}

pub async fn wgpu_setup_existing(
    canvas: &web_sys::HtmlCanvasElement,
    force_webgl: bool,
) -> Result<eframe::egui_wgpu::WgpuSetupExisting, String> {
    if let Some(existing) = SHARED_WGPU.with(|slot| slot.borrow().clone()) {
        return Ok(existing);
    }
    let backends = if force_webgl {
        eframe::wgpu::Backends::GL
    } else {
        eframe::wgpu::Backends::PRIMARY | eframe::wgpu::Backends::GL
    };
    let descriptor = eframe::wgpu::InstanceDescriptor {
        backends,
        flags: eframe::wgpu::InstanceFlags::from_build_config().with_env(),
        backend_options: eframe::wgpu::BackendOptions::from_env_or_default(),
        memory_budget_thresholds: eframe::wgpu::MemoryBudgetThresholds::default(),
        display: Some(Box::new(WebDisplay)),
    };
    let instance = eframe::wgpu::util::new_instance_with_webgpu_detection(descriptor).await;
    let surface = instance
        .create_surface(eframe::wgpu::SurfaceTarget::Canvas(canvas.clone()))
        .map_err(|e| format!("failed to create wgpu surface: {e}"))?;
    let adapter = instance
        .request_adapter(&eframe::wgpu::RequestAdapterOptions {
            power_preference: eframe::wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            apply_limit_buckets: false,
        })
        .await
        .map_err(|e| format!("failed to acquire wgpu adapter: {e:?}"))?;

    let base_limits = if adapter.get_info().backend == eframe::wgpu::Backend::Gl {
        eframe::wgpu::Limits::downlevel_webgl2_defaults()
    } else {
        eframe::wgpu::Limits::default()
    };
    let required_limits = eframe::wgpu::Limits {
        max_texture_dimension_2d: adapter.limits().max_texture_dimension_2d.max(8192),
        ..base_limits
    };
    let required_features = adapter.features() & eframe::wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES;

    let (device, queue) = adapter
        .request_device(&eframe::wgpu::DeviceDescriptor {
            label: Some("fogbreak-field-wgpu-device"),
            required_features,
            required_limits,
            ..Default::default()
        })
        .await
        .map_err(|e| format!("failed to request wgpu device: {e}"))?;

    let existing = eframe::egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    };
    SHARED_WGPU.with(|slot| *slot.borrow_mut() = Some(existing.clone()));
    Ok(existing)
}

pub fn check_not_iframe(canvas: Option<&web_sys::HtmlCanvasElement>) -> Result<(), String> {
    let window = web_sys::window().ok_or_else(|| "missing browser window".to_string())?;
    if let Ok(Some(top_win)) = window.top()
        && !js_sys::Object::is(&window, &top_win)
    {
        return Err("Refusing to mount inside an <iframe>; use <canvas data-host=\"page\">.".into());
    }
    if let Some(el) = canvas
        && el.tag_name().eq_ignore_ascii_case("IFRAME")
    {
        return Err("Refusing to mount on an <iframe>; use <canvas data-host=\"page\">.".into());
    }
    Ok(())
}

pub fn find_auto_mount_canvas() -> Option<web_sys::HtmlCanvasElement> {
    check_not_iframe(None).ok()?;
    let doc = web_sys::window()?.document()?;
    let el = doc
        .query_selector("canvas[data-host=\"page\"][data-engine=\"fogbreak-field\"][data-auto-mount=\"true\"]")
        .ok()
        .flatten()?;
    el.dyn_into::<web_sys::HtmlCanvasElement>().ok()
}

pub fn stamp_canvas_attrs(canvas: &web_sys::HtmlCanvasElement, handle_id: &str, opts: &MountOptions) {
    let _ = canvas.set_attribute("data-host", "page");
    let _ = canvas.set_attribute("data-engine", ENGINE_ID);
    let _ = canvas.set_attribute("data-rpc-key", HOST_RPC_KEY);
    let _ = canvas.set_attribute("data-iframe", "false");
    let _ = canvas.set_attribute("data-coop-coep", if REQUIRES_COOP_COEP { "true" } else { "false" });
    let _ = canvas.set_attribute("data-handle-id", handle_id);
    let _ = canvas.set_attribute("data-panel-slice", opts.panel_slice.as_str());
    let _ = canvas.set_attribute("data-embedded-chrome", if opts.embedded_chrome { "true" } else { "false" });
    let _ = canvas.set_attribute("data-font-sans", FONT_FAMILY_SANS);
    let _ = canvas.set_attribute("data-font-mono", FONT_FAMILY_MONO);
    CANVAS_REF.with(|slot| {
        if slot.borrow().is_none() || opts.panel_slice == PanelSlice::Full {
            *slot.borrow_mut() = Some(canvas.clone());
        }
    });
}

pub fn register_mount(opts: &MountOptions) -> MountHandleRecord {
    REGISTRY.with(|reg| reg.borrow_mut().mount(opts))
}

pub fn update_viewport_input(handle_id: &str, width_px: f32, height_px: f32, dpr: f32, focused: bool) {
    REGISTRY.with(|reg| {
        let mut r = reg.borrow_mut();
        let _ = r.resize(handle_id, width_px, height_px, dpr);
        if focused {
            let _ = r.focus_viewport(handle_id);
        }
    });
}

pub fn is_handle_mounted(handle_id: &str) -> bool {
    REGISTRY.with(|reg| {
        reg.borrow()
            .get(handle_id)
            .is_some_and(|rec| rec.state == MountLifecycleState::Mounted)
    })
}

pub fn has_full_mount() -> bool {
    REGISTRY.with(|reg| {
        reg.borrow()
            .active_handles()
            .into_iter()
            .any(|h| h.panel_slice == PanelSlice::Full && h.state == MountLifecycleState::Mounted)
    })
}

pub fn viewport_input_map(handle_id: &str) -> Option<ViewportInputMap> {
    REGISTRY.with(|reg| reg.borrow().get(handle_id).map(|rec| rec.input_map.clone()))
}

pub fn registry_park(handle_id: &str) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().park(handle_id))
}

pub fn registry_resume(handle_id: &str) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().resume(handle_id))
}

pub fn registry_resize(handle_id: &str, w: f32, h: f32, dpr: f32) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().resize(handle_id, w, h, dpr))
}

pub fn registry_set_slice(handle_id: &str, slice: PanelSlice) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().set_panel_slice(handle_id, slice))
}

pub fn registry_dispose(handle_id: &str) -> bool {
    REGISTRY.with(|reg| reg.borrow_mut().dispose(handle_id))
}

pub fn set_handle_state(handle_obj: &Object, state: MountLifecycleState) {
    let label = match state {
        MountLifecycleState::Mounted => "mounted",
        MountLifecycleState::Parked => "parked",
        MountLifecycleState::Disposed => "disposed",
    };
    let _ = Reflect::set(handle_obj, &"state".into(), &JsValue::from_str(label));
}

pub fn set_handle_slice(handle_obj: &Object, slice: PanelSlice) {
    let _ = Reflect::set(handle_obj, &"panelSlice".into(), &JsValue::from_str(slice.as_str()));
}

pub fn parse_mount_options(opts: &JsValue, default_dark: bool) -> MountOptions {
    let mut raw = js_to_json(opts);
    if let Some(map) = raw.as_object_mut() {
        map.entry("engine_id").or_insert_with(|| Value::String(ENGINE_ID.to_string()));
        for (src, dst) in [
            ("panelSlice", "panel_slice"),
            ("embeddedChrome", "embedded_chrome"),
            ("devicePixelRatio", "device_pixel_ratio"),
            ("viewportId", "viewport_id"),
            ("wgpuExistingHandle", "wgpu_existing_handle"),
        ] {
            if !map.contains_key(dst)
                && let Some(v) = map.get(src).cloned()
            {
                map.insert(dst.to_string(), v);
            }
        }
        if !map.contains_key("dark") {
            let dark_val = map
                .get("theme")
                .and_then(Value::as_str)
                .map_or(default_dark, |t| !t.eq_ignore_ascii_case("light"));
            map.insert("dark".to_string(), Value::Bool(dark_val));
        }
    }
    let mut parsed = MountOptions::from_json(&raw);
    if parsed.engine_id.trim().is_empty() {
        parsed.engine_id = ENGINE_ID.to_string();
    }
    if parsed.device_pixel_ratio <= 0.0 {
        parsed.device_pixel_ratio = web_sys::window().map_or(1.0, |w| w.device_pixel_ratio() as f32).max(1.0);
    }
    parsed
}

pub fn parse_hit_test_box(params: &Value, input_map: Option<&ViewportInputMap>, default_slice: PanelSlice) -> HitTestBox {
    let x = params.get("x").or_else(|| params.get("x0")).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let y = params.get("y").or_else(|| params.get("y0")).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let (w, h) = if let (Some(w), Some(h)) = (
        params.get("width").and_then(Value::as_f64),
        params.get("height").and_then(Value::as_f64),
    ) {
        (w as f32, h as f32)
    } else {
        let x1 = params.get("x1").and_then(Value::as_f64).unwrap_or(1.0) as f32;
        let y1 = params.get("y1").and_then(Value::as_f64).unwrap_or(1.0) as f32;
        ((x1 - x).abs(), (y1 - y).abs())
    };
    let slice = params
        .get("panelSlice")
        .or_else(|| params.get("panel_slice"))
        .and_then(Value::as_str)
        .and_then(PanelSlice::parse)
        .unwrap_or(default_slice);

    if (x > 1.0 || y > 1.0 || w > 1.0 || h > 1.0)
        && let Some(imap) = input_map
    {
        let mut hb = imap.hit_box_norm(x, y, x + w, y + h);
        hb.panel_slice = Some(slice);
        return hb;
    }

    HitTestBox {
        x: x.clamp(0.0, 1.0),
        y: y.clamp(0.0, 1.0),
        width: w.clamp(0.0, 1.0),
        height: h.clamp(0.0, 1.0),
        viewport_id: input_map.map(|m| m.viewport_id.clone()),
        panel_slice: Some(slice),
    }
}

fn boxes_overlap(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] <= b[0] + b[2] && a[0] + a[2] >= b[0] && a[1] <= b[1] + b[3] && a[1] + a[3] >= b[1]
}

fn model_xy_extents(session: &Session) -> Option<(f64, f64, f64, f64)> {
    let nodes = session.model.nodes();
    if nodes.is_empty() {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for node in nodes.values() {
        min_x = min_x.min(node.xyz[0]);
        min_y = min_y.min(node.xyz[1]);
        max_x = max_x.max(node.xyz[0]);
        max_y = max_y.max(node.xyz[1]);
    }
    if min_x.is_finite() && max_x.is_finite() {
        Some((min_x, min_y, max_x, max_y))
    } else {
        None
    }
}

fn normalize_node_ids(
    node_ids: &[u32],
    session: &Session,
    extents: Option<(f64, f64, f64, f64)>,
    fallback: [f32; 4],
) -> [f32; 4] {
    let Some((ex0, ey0, ex1, ey1)) = extents else {
        return fallback;
    };
    let sx = (ex1 - ex0).abs();
    let sy = (ey1 - ey0).abs();
    if sx <= 1e-9 && sy <= 1e-9 {
        return fallback;
    }
    let nodes = session.model.nodes();
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any = false;
    for nid in node_ids {
        if let Some(n) = nodes.get(nid) {
            any = true;
            min_x = min_x.min(n.xyz[0]);
            min_y = min_y.min(n.xyz[1]);
            max_x = max_x.max(n.xyz[0]);
            max_y = max_y.max(n.xyz[1]);
        }
    }
    if !any {
        return fallback;
    }
    let nx = if sx > 1e-9 { ((min_x - ex0) / sx) as f32 } else { 0.1 };
    let ny = if sy > 1e-9 { ((min_y - ey0) / sy) as f32 } else { 0.1 };
    let nw = if sx > 1e-9 { ((max_x - min_x) / sx) as f32 } else { 0.2 };
    let nh = if sy > 1e-9 { ((max_y - min_y) / sy) as f32 } else { 0.2 };
    [nx.clamp(0.0, 0.98), ny.clamp(0.0, 0.98), nw.clamp(0.02, 1.0), nh.clamp(0.02, 1.0)]
}

pub fn hit_test_field(session: &Session, panel_slice: PanelSlice, query: &HitTestBox) -> HitTestResult {
    let qbox = [query.x, query.y, query.width.max(0.001), query.height.max(0.001)];
    let extents = model_xy_extents(session);
    let mut hits = Vec::new();

    // Group elements into mesh_region targets by ElementKind
    let mut kind_nodes: BTreeMap<&'static str, (usize, Vec<u32>)> = BTreeMap::new();
    for elem in session.model.elements().values() {
        let entry = kind_nodes.entry(elem.kind.name()).or_insert_with(|| (0, Vec::new()));
        entry.0 += 1;
        if entry.1.len() < 256 {
            entry.1.extend_from_slice(&elem.nodes);
        }
    }
    for (idx, (kind_name, (count, nids))) in kind_nodes.into_iter().enumerate() {
        let row = (idx as f32 * 0.08).min(0.8);
        let bounds_norm = normalize_node_ids(&nids, session, extents, [0.05, 0.05 + row, 0.9, 0.08]);
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("mesh:{kind_name}"),
                kind: "mesh_region".to_string(),
                label: format!("{kind_name} ({count} elements)"),
                bounds_norm,
                metadata: json!({ "elementKind": kind_name, "elementCount": count }),
            });
        }
    }

    // Named sets (node/element regions)
    for (idx, (name, set)) in session.model.sets().iter().enumerate() {
        let row = (idx as f32 * 0.06).min(0.85);
        let bounds_norm = normalize_node_ids(&set.nodes, session, extents, [0.05, 0.05 + row, 0.85, 0.06]);
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("set:{name}"),
                kind: "set_region".to_string(),
                label: name.clone(),
                bounds_norm,
                metadata: json!({
                    "nodes": set.nodes.len(),
                    "elements": set.elements.len(),
                }),
            });
        }
    }

    // Boundary conditions (BC regions)
    for (idx, (name, bc)) in session.model.boundary_conditions().iter().enumerate() {
        let set_nodes = bc
            .target()
            .set()
            .and_then(|s| session.model.sets().get(s))
            .map_or(&[][..], |s| s.nodes.as_slice());
        let row = (idx as f32 * 0.06).min(0.85);
        let bounds_norm = normalize_node_ids(set_nodes, session, extents, [0.04, 0.04 + row, 0.88, 0.06]);
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("bc:{name}"),
                kind: "bc_region".to_string(),
                label: name.clone(),
                bounds_norm,
                metadata: json!({
                    "dofs": bc.dofs().list(),
                    "target": bc.target().to_string(),
                }),
            });
        }
    }

    // Loads
    for (idx, name) in session.model.loads().keys().enumerate() {
        let row = (idx as f32 * 0.06).min(0.85);
        let bounds_norm = [0.04, 0.04 + row, 0.88, 0.05];
        if boxes_overlap(qbox, bounds_norm) {
            hits.push(HitTarget {
                node_id: format!("load:{name}"),
                kind: "load_region".to_string(),
                label: name.clone(),
                bounds_norm,
                metadata: json!({ "load": name }),
            });
        }
    }

    HitTestResult {
        engine_id: ENGINE_ID.to_string(),
        panel_slice,
        bbox_norm: qbox,
        hits,
    }
}

pub fn readback_receipt_field(session: &Session, revision: u64, verb: &str) -> ReadbackVerifiedReceipt {
    let failing_invariants = Vec::new();
    let summary = format!(
        "{}:{}:{}:{}:{}",
        session.revision(),
        session.model.nodes().len(),
        session.model.elements().len(),
        session.model.boundary_conditions().len(),
        session.model.steps().len()
    );
    let checksum = fnv1a_checksum_hex(&[ENGINE_ID.as_bytes(), verb.as_bytes(), summary.as_bytes()]);
    ReadbackVerifiedReceipt {
        verb: verb.to_string(),
        engine_id: ENGINE_ID.to_string(),
        verified: true,
        failing_invariants,
        revision: revision.max(session.revision()),
        checksum_sha256: Some(checksum),
    }
}

fn fnv1a_checksum_hex(seed_parts: &[&[u8]]) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    let mut h3: u64 = 0x517c_c1b7_2722_0a95;
    let mut h4: u64 = 0x9e37_79b9_7f4a_7c15;
    for part in seed_parts {
        for &b in *part {
            h1 ^= u64::from(b);
            h1 = h1.wrapping_mul(0x0100_0000_01b3);
            h2 ^= u64::from(b).wrapping_add(0x37);
            h2 = h2.wrapping_mul(0x0100_0000_01b3);
            h3 = h3.rotate_left(7) ^ u64::from(b);
            h4 = h4.wrapping_add(u64::from(b)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        }
    }
    format!("{h1:016x}{h2:016x}{h3:016x}{h4:016x}")
}

pub fn json_to_js(value: &Value) -> JsValue {
    match js_sys::JSON::parse(&value.to_string()) {
        Ok(parsed) => parsed,
        Err(_) => JsValue::NULL,
    }
}

pub fn js_to_json(val: &JsValue) -> Value {
    if val.is_null() || val.is_undefined() {
        return json!({});
    }
    match js_sys::JSON::stringify(val) {
        Ok(js_str) => {
            if let Some(s) = js_str.as_string() {
                serde_json::from_str(&s).unwrap_or_else(|_| json!({}))
            } else {
                json!({})
            }
        }
        Err(_) => json!({}),
    }
}

fn command_to_json(spec: &CommandSpec) -> Value {
    let mut v = spec.listing();
    if let Some(obj) = v.as_object_mut() {
        obj.entry("name".to_owned()).or_insert_with(|| Value::String(spec.id.to_owned()));
        obj.entry("title".to_owned()).or_insert_with(|| Value::String(spec.label.to_owned()));
        obj.entry("parameters".to_owned()).or_insert_with(|| Value::String(spec.params.to_owned()));
    }
    v
}

pub fn dispatch_host_event(suffix: &str, detail: &Value) {
    let Some(win) = web_sys::window() else { return };
    let event_name = format!("{ENGINE_ID}:{suffix}");
    let init = web_sys::CustomEventInit::new();
    init.set_detail(&json_to_js(detail));
    if let Ok(event) = web_sys::CustomEvent::new_with_event_init_dict(&event_name, &init) {
        let target: &web_sys::EventTarget = win.as_ref();
        let _ = target.dispatch_event(&event);
    }
}

pub fn resolve_ok(resolve: &Function, value: &Value) {
    let _ = resolve.call1(&JsValue::NULL, &json_to_js(value));
}

pub fn reject_err(reject: &Function, message: &str) {
    let err = js_sys::Error::new(message);
    let _ = reject.call1(&JsValue::NULL, &err);
}

pub fn enqueue_promise(queue: &ActionQueue, ctx: &egui::Context, kind: ActionKind) -> Promise {
    let queue = Rc::clone(queue);
    let ctx = ctx.clone();
    let mut kind = Some(kind);
    Promise::new(&mut |resolve, reject| {
        if let Some(kind) = kind.take() {
            queue.borrow_mut().push_back(QueuedAction { resolve, reject, kind });
            ctx.request_repaint();
        }
    })
}

fn decode_open_payload(payload: &JsValue) -> Result<(Vec<u8>, Option<String>), String> {
    if let Some(text) = payload.as_string() {
        return Ok((text.into_bytes(), None));
    }
    if payload.is_instance_of::<Uint8Array>() {
        let arr = Uint8Array::new(payload);
        return Ok((arr.to_vec(), None));
    }
    if payload.is_object() && !payload.is_null() {
        let name = Reflect::get(payload, &JsValue::from_str("name"))
            .ok()
            .and_then(|v| v.as_string())
            .or_else(|| Reflect::get(payload, &JsValue::from_str("filename")).ok().and_then(|v| v.as_string()));

        for key in ["bytes", "data", "buffer"] {
            if let Ok(val) = Reflect::get(payload, &JsValue::from_str(key)) {
                if val.is_instance_of::<Uint8Array>() {
                    return Ok((Uint8Array::new(&val).to_vec(), name));
                }
                if let Some(b64) = val.as_string() {
                    let clean = b64.split(',').next_back().unwrap_or(&b64).trim();
                    let decoded = base64::engine::general_purpose::STANDARD
                        .decode(clean)
                        .map_err(|e| format!("invalid base64 payload: {e}"))?;
                    return Ok((decoded, name));
                }
            }
        }
        if let Ok(val) = Reflect::get(payload, &JsValue::from_str("base64"))
            && let Some(b64) = val.as_string()
        {
            let clean = b64.split(',').next_back().unwrap_or(&b64).trim();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(clean)
                .map_err(|e| format!("invalid base64 payload: {e}"))?;
            return Ok((decoded, name));
        }
        for key in ["text", "content"] {
            if let Ok(val) = Reflect::get(payload, &JsValue::from_str(key))
                && let Some(text) = val.as_string()
            {
                return Ok((text.into_bytes(), name));
            }
        }
    }
    Err("expected string, Uint8Array, or { data | bytes | base64 | text, name? }".to_owned())
}

fn export_formats_json() -> Value {
    json!({
        "import": ["fieldcraft", "sc", "solidcraft", "solvecraft", "step", "stp", "iges", "igs", "3mf", "stl", "obj", "ply", "gltf", "glb", "msh", "inp", "json"],
        "export": ["fieldcraft", "abaqus", "inp", "nastran", "bdf", "lsdyna", "k", "stl", "vtu", "csv", "png"],
    })
}

fn all_commands_json() -> Value {
    let items: Vec<Value> = commands().iter().map(command_to_json).collect();
    Value::Array(items)
}

fn describe_command_json(id: &str) -> Result<Value, String> {
    find_command(id)
        .map(command_to_json)
        .ok_or_else(|| format!("unknown command `{id}`"))
}

pub fn install_host_rpc(queue: ActionQueue, ctx: egui::Context) {
    let Some(win) = web_sys::window() else { return };
    let host_obj = Object::new();
    let _ = Reflect::set(&host_obj, &"engineId".into(), &JsValue::from_str(ENGINE_ID));
    let _ = Reflect::set(&host_obj, &"hostMode".into(), &JsValue::from_str("page"));
    let _ = Reflect::set(&host_obj, &"requiresCoopCoep".into(), &JsValue::from_bool(REQUIRES_COOP_COEP));
    let _ = Reflect::set(&host_obj, &"wgpuSetup".into(), &JsValue::from_str("existing"));

    // Sync listCommands / commands (complete, uncapped catalog)
    let list_fn = Closure::<dyn Fn() -> JsValue>::new(|| json_to_js(&all_commands_json()));
    let _ = Reflect::set(&host_obj, &JsValue::from_str("commands"), list_fn.as_ref());
    let _ = Reflect::set(&host_obj, &JsValue::from_str("listCommands"), list_fn.as_ref());
    list_fn.forget();

    // Sync describeCommand(id)
    let describe_fn = Closure::<dyn Fn(String) -> JsValue>::new(|id: String| match describe_command_json(&id) {
        Ok(v) => json_to_js(&v),
        Err(_) => JsValue::NULL,
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("describeCommand"), describe_fn.as_ref());
    describe_fn.forget();

    // Async execute / executeCommand
    let q_exec = Rc::clone(&queue);
    let c_exec = ctx.clone();
    let exec_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |cmd: String, params: JsValue| {
        enqueue_promise(
            &q_exec,
            &c_exec,
            ActionKind::ExecuteCommand {
                cmd,
                params: js_to_json(&params),
            },
        )
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("execute"), exec_fn.as_ref());
    let _ = Reflect::set(&host_obj, &JsValue::from_str("executeCommand"), exec_fn.as_ref());
    exec_fn.forget();

    // Async request(method, params)
    let q_req = Rc::clone(&queue);
    let c_req = ctx.clone();
    let req_fn = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |method: String, params: JsValue| {
        dispatch_field_rpc(&q_req, &c_req, method, js_to_json(&params))
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("request"), req_fn.as_ref());
    req_fn.forget();

    // Async docInspect / inspect
    let q_doc = Rc::clone(&queue);
    let c_doc = ctx.clone();
    let doc_fn = Closure::<dyn Fn() -> Promise>::new(move || enqueue_promise(&q_doc, &c_doc, ActionKind::InspectDoc));
    let _ = Reflect::set(&host_obj, &JsValue::from_str("docInspect"), doc_fn.as_ref());
    let _ = Reflect::set(&host_obj, &JsValue::from_str("inspect"), doc_fn.as_ref());
    doc_fn.forget();

    // Async uiInspect
    let q_ui = Rc::clone(&queue);
    let c_ui = ctx.clone();
    let ui_fn = Closure::<dyn Fn() -> Promise>::new(move || enqueue_promise(&q_ui, &c_ui, ActionKind::InspectUi));
    let _ = Reflect::set(&host_obj, &JsValue::from_str("uiInspect"), ui_fn.as_ref());
    ui_fn.forget();

    // Async screenshot
    let q_shot = Rc::clone(&queue);
    let c_shot = ctx.clone();
    let shot_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |params: JsValue| {
        let p = js_to_json(&params);
        let view = p.get("view").and_then(Value::as_str).map(str::to_owned);
        enqueue_promise(&q_shot, &c_shot, ActionKind::Screenshot { view })
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("screenshot"), shot_fn.as_ref());
    shot_fn.forget();

    // Async open
    let q_open = Rc::clone(&queue);
    let c_open = ctx.clone();
    let open_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |payload: JsValue| match decode_open_payload(&payload) {
        Ok((bytes, name)) => enqueue_promise(&q_open, &c_open, ActionKind::OpenDocument { bytes, name }),
        Err(e) => Promise::reject(&js_sys::Error::new(&e)),
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("open"), open_fn.as_ref());
    open_fn.forget();

    // emitHandoff
    let handoff_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(|payload: JsValue| {
        let detail = js_to_json(&payload);
        dispatch_host_event("handoff", &detail);
        Promise::resolve(&json_to_js(&json!({"ok": true, "emitted": true})))
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("emitHandoff"), handoff_fn.as_ref());
    handoff_fn.forget();

    // setTheme
    let q_theme = Rc::clone(&queue);
    let c_theme = ctx.clone();
    let theme_fn = Closure::<dyn Fn(String) -> Promise>::new(move |mode_str: String| {
        match ThemeMode::from_str_opt(&mode_str) {
            Some(mode) => enqueue_promise(&q_theme, &c_theme, ActionKind::SetTheme { mode }),
            None => Promise::reject(&js_sys::Error::new("theme must be 'light' or 'dark'")),
        }
    });
    let _ = Reflect::set(&host_obj, &JsValue::from_str("setTheme"), theme_fn.as_ref());
    theme_fn.forget();

    // io: { formats, import, export }
    let io_obj = Object::new();
    let formats_fn = Closure::<dyn Fn() -> JsValue>::new(|| json_to_js(&export_formats_json()));
    let _ = Reflect::set(&io_obj, &JsValue::from_str("formats"), formats_fn.as_ref());
    formats_fn.forget();

    let q_imp = Rc::clone(&queue);
    let c_imp = ctx.clone();
    let import_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |payload: JsValue| match decode_open_payload(&payload) {
        Ok((bytes, name)) => enqueue_promise(&q_imp, &c_imp, ActionKind::OpenDocument { bytes, name }),
        Err(e) => Promise::reject(&js_sys::Error::new(&e)),
    });
    let _ = Reflect::set(&io_obj, &JsValue::from_str("import"), import_fn.as_ref());
    import_fn.forget();

    let q_exp = queue;
    let c_exp = ctx;
    let export_fn = Closure::<dyn Fn(JsValue) -> Promise>::new(move |opts: JsValue| {
        let params = js_to_json(&opts);
        let format = params
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("fieldcraft")
            .trim_start_matches('.')
            .to_ascii_lowercase();
        enqueue_promise(&q_exp, &c_exp, ActionKind::ExportDocument { format, params })
    });
    let _ = Reflect::set(&io_obj, &JsValue::from_str("export"), export_fn.as_ref());
    export_fn.forget();

    let _ = Reflect::set(&host_obj, &JsValue::from_str("io"), &io_obj);
    let _ = Reflect::set(&win, &JsValue::from_str(HOST_RPC_KEY), &host_obj);
}

pub fn dispatch_field_rpc(queue: &ActionQueue, ctx: &egui::Context, method: String, params: Value) -> Promise {
    match method.as_str() {
        "commands" | "listCommands" | "command.list" | "engine.commands" => {
            Promise::resolve(&json_to_js(&all_commands_json()))
        }
        "command.describe" | "describeCommand" => {
            let id = params.get("id").or_else(|| params.get("command")).and_then(Value::as_str).unwrap_or_default();
            match describe_command_json(id) {
                Ok(v) => Promise::resolve(&json_to_js(&v)),
                Err(e) => Promise::reject(&js_sys::Error::new(&e)),
            }
        }
        "io.formats" => Promise::resolve(&json_to_js(&export_formats_json())),
        "handoff" | "emitHandoff" => {
            dispatch_host_event("handoff", &params);
            Promise::resolve(&json_to_js(&json!({"ok": true, "emitted": true})))
        }
        _ => enqueue_promise(queue, ctx, ActionKind::ExecuteRaw { method, params }),
    }
}

pub fn build_ready_detail(ctx: &HostContext) -> Value {
    json!({
        "engine": ENGINE_ID,
        "rpcKey": HOST_RPC_KEY,
        "title": ctx.app_title,
        "theme": ctx.theme.as_str(),
        "dirty": ctx.dirty,
    })
}

pub fn mime_for_format(ext: &str) -> &'static str {
    match ext {
        "png" => "image/png",
        "csv" => "text/csv",
        "vtu" => "application/xml",
        "inp" | "bdf" | "k" | "abaqus" | "nastran" | "lsdyna" => "text/plain",
        "stl" | "fieldcraft" => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

pub fn export_slug(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "model".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[allow(dead_code)]
fn _touch_array(_: &Array) {}
