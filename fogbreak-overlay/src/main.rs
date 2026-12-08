#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

#[cfg(target_arch = "wasm32")]
mod host_bridge;
#[cfg(target_arch = "wasm32")]
mod theme;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-field only runs on wasm32-unknown-unknown");
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen]
pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: wasm_bindgen::JsValue) -> js_sys::Promise {
    web_app::mount_canvas(canvas, opts)
}

#[cfg(target_arch = "wasm32")]
fn main() {
    web_app::start();
}

#[cfg(target_arch = "wasm32")]
mod web_app {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::OnceLock;
    use std::sync::mpsc::{Receiver, Sender};

    use base64::Engine as _;
    use eframe::egui;
    use fieldcraft_engine::Session;
    use fieldcraft_ui_egui::files::{Kind, PrefsStore, Services};
    use fieldcraft_ui_egui::{ControlRequest, ModelApp, browser, context, control, toolbar, viewport};
    use fogbreak_craft_mount::{
        HitTestBox, HitTestResult, MountLifecycleState, MountOptions, PanelSlice, ReadbackVerifiedReceipt, SliceApp,
    };
    use fogbreak_craft_theme::FONT_FAMILY_SANS;
    use js_sys::{Function, Object, Promise, Reflect};
    use serde_json::{Value, json};
    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_futures::future_to_promise;

    use crate::host_bridge::{
        self, ActionKind, ActionQueue, HostContext, build_ready_detail, dispatch_host_event, encode_b64, export_slug,
        install_host_rpc, mime_for_format, reject_err, resolve_ok,
    };
    use crate::theme::{self, ThemeMode};

    const DEPTH_BITS: u8 = 24;
    const PREFS_STORAGE_KEY: &str = "fogbreak:field:prefs";

    static LOGGER_INIT: OnceLock<()> = OnceLock::new();

    thread_local! {
        static SHARED_APP: RefCell<Option<Rc<RefCell<SharedField>>>> = const { RefCell::new(None) };
    }

    struct PendingControlReply {
        rx: Receiver<Value>,
        resolve: Function,
        reject: Function,
    }

    struct SliceSlot {
        handle_id: String,
        panel_slice: PanelSlice,
        embedded_chrome: bool,
        canvas: web_sys::HtmlCanvasElement,
        runner: Option<eframe::WebRunner>,
        ctx: Option<egui::Context>,
    }

    struct SharedField {
        app: ModelApp,
        queue: ActionQueue,
        control_tx: Sender<ControlRequest>,
        pending_replies: Vec<PendingControlReply>,
        host_ctx: HostContext,
        applied_style: Option<(ThemeMode, bool)>,
        last_ui_dark: bool,
        ready_emitted: bool,
        last_dirty: bool,
    }

    fn local_storage() -> Option<web_sys::Storage> {
        web_sys::window()?.local_storage().ok().flatten()
    }

    fn js_err(val: JsValue) -> String {
        val.as_string().unwrap_or_else(|| format!("{val:?}"))
    }

    fn browser_services() -> Services {
        let prefs = PrefsStore {
            load: Box::new(|| local_storage()?.get_item(PREFS_STORAGE_KEY).ok().flatten().map(String::into_bytes)),
            save: Box::new(|bytes| {
                let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
                local_storage()
                    .ok_or_else(|| "browser storage is unavailable".to_owned())?
                    .set_item(PREFS_STORAGE_KEY, text)
                    .map_err(js_err)
            }),
        };
        Services {
            prefs: Some(prefs),
            ..Default::default()
        }
    }

    fn sanitize_filename(raw: Option<&str>, fallback: &str) -> String {
        let tail = raw.unwrap_or(fallback).rsplit(['/', '\\']).next().unwrap_or(fallback);
        let clean: String = tail
            .chars()
            .filter(|c| !c.is_control() && *c != '/' && *c != '\\')
            .take(160)
            .collect();
        if clean.is_empty() || clean == "." || clean == ".." {
            fallback.to_owned()
        } else {
            clean
        }
    }

    impl SharedField {
        fn new(cc: &eframe::CreationContext<'_>, dark: bool) -> Self {
            fieldcraft_io::recovery::set_clock(|| js_sys::Date::now().max(0.0) as u64);

            let mode = if dark { ThemeMode::Dark } else { ThemeMode::Light };
            theme::sync_dom_theme(mode);

            let mut app = ModelApp::new(Session::default()).with_services(browser_services());
            app.ui.dark = mode.is_dark();

            if let Some(rs) = &cc.wgpu_render_state {
                app.set_wgpu(rs, DEPTH_BITS, rs.msaa_samples, &cc.egui_ctx);
            }

            let (control_tx, control_rx) = std::sync::mpsc::channel();
            app = app.with_control(control_rx);

            if let Some(sample) = sample_in_query(&query()) {
                app.open_sample(&sample);
            }

            let queue: ActionQueue = Rc::new(RefCell::new(VecDeque::new()));
            install_host_rpc(Rc::clone(&queue), cc.egui_ctx.clone());

            let dirty = app.session.is_dirty();
            let ui_dark = app.ui.dark;
            let host_ctx = HostContext {
                app_title: "Fogbreak Field".to_owned(),
                theme: mode,
                dirty,
            };

            Self {
                app,
                queue,
                control_tx,
                pending_replies: Vec::new(),
                host_ctx,
                applied_style: None,
                last_ui_dark: ui_dark,
                ready_emitted: false,
                last_dirty: dirty,
            }
        }

        fn send_control(&mut self, method: &str, params: Value, resolve: Function, reject: Function, ctx: &egui::Context) {
            let (tx, rx) = std::sync::mpsc::channel();
            let req = ControlRequest::new(method.to_owned(), params, tx);
            if self.control_tx.send(req).is_err() {
                reject_err(&reject, "control channel closed");
                return;
            }
            self.pending_replies.push(PendingControlReply { rx, resolve, reject });
            ctx.request_repaint();
        }

        fn drain_actions(&mut self, ctx: &egui::Context) {
            let actions: Vec<_> = self.queue.borrow_mut().drain(..).collect();
            for action in actions {
                match action.kind {
                    ActionKind::ExecuteCommand { cmd, params } => {
                        self.send_control(
                            "engine.execute",
                            json!({ "command": cmd, "params": params }),
                            action.resolve,
                            action.reject,
                            ctx,
                        );
                    }
                    ActionKind::ExecuteRaw { method, params } => match method.as_str() {
                        "doc.inspect" | "session.inspect" => {
                            self.handle_doc_inspect(&action.resolve, &action.reject);
                        }
                        "theme.set" => {
                            let mode_str = params
                                .get("theme")
                                .or_else(|| params.get("mode"))
                                .and_then(Value::as_str)
                                .unwrap_or("dark");
                            match ThemeMode::from_str_opt(mode_str) {
                                Some(mode) => {
                                    self.apply_theme_mode(ctx, mode);
                                    resolve_ok(&action.resolve, &json!({ "theme": mode.as_str() }));
                                }
                                None => reject_err(&action.reject, "theme must be 'light' or 'dark'"),
                            }
                        }
                        "selection.hitTest" => {
                            let slice = params
                                .get("panelSlice")
                                .or_else(|| params.get("panel_slice"))
                                .and_then(Value::as_str)
                                .and_then(PanelSlice::parse)
                                .unwrap_or(PanelSlice::Viewport);
                            let handle_id = params.get("handleId").and_then(Value::as_str).unwrap_or("");
                            let imap = host_bridge::viewport_input_map(handle_id);
                            let hb = host_bridge::parse_hit_test_box(&params, imap.as_ref(), slice);
                            let res = host_bridge::hit_test_field(&self.app.session, slice, &hb);
                            match serde_json::to_value(&res) {
                                Ok(v) => resolve_ok(&action.resolve, &v),
                                Err(e) => reject_err(&action.reject, &e.to_string()),
                            }
                        }
                        "beforeStop.readbackReceipt" => {
                            let verb = params.get("verb").and_then(Value::as_str).unwrap_or("beforeStop");
                            let receipt = host_bridge::readback_receipt_field(
                                &self.app.session,
                                self.app.session.revision(),
                                verb,
                            );
                            match serde_json::to_value(&receipt) {
                                Ok(v) => resolve_ok(&action.resolve, &v),
                                Err(e) => reject_err(&action.reject, &e.to_string()),
                            }
                        }
                        "io.import" => {
                            let name = params.get("name").and_then(Value::as_str).map(str::to_owned);
                            if let Some(b64) = params.get("base64").or_else(|| params.get("data")).and_then(Value::as_str) {
                                let clean = b64.split(',').next_back().unwrap_or(b64).trim();
                                match base64::engine::general_purpose::STANDARD.decode(clean) {
                                    Ok(bytes) => self.handle_open(bytes, name, &action.resolve, &action.reject),
                                    Err(e) => reject_err(&action.reject, &format!("invalid base64: {e}")),
                                }
                            } else if let Some(arr) = params.get("bytes").and_then(Value::as_array) {
                                let bytes: Vec<u8> = arr.iter().filter_map(Value::as_u64).map(|v| v as u8).collect();
                                if bytes.is_empty() {
                                    reject_err(&action.reject, "import requires non-empty `bytes`");
                                } else {
                                    self.handle_open(bytes, name, &action.resolve, &action.reject);
                                }
                            } else if let Some(text) = params.get("text").or_else(|| params.get("content")).and_then(Value::as_str) {
                                if text.is_empty() {
                                    reject_err(&action.reject, "import requires non-empty `text`");
                                } else {
                                    self.handle_open(text.as_bytes().to_vec(), name, &action.resolve, &action.reject);
                                }
                            } else {
                                reject_err(&action.reject, "missing `data`, `base64`, `bytes`, or `text`");
                            }
                        }
                        "io.export" => {
                            let format = params
                                .get("format")
                                .and_then(Value::as_str)
                                .unwrap_or("fieldcraft")
                                .trim_start_matches('.')
                                .to_ascii_lowercase();
                            self.handle_export(&format, &params, &action.resolve, &action.reject);
                        }
                        "screenshot" => {
                            let view = params.get("view").and_then(Value::as_str);
                            self.handle_screenshot(ctx, view, &action.resolve, &action.reject);
                        }
                        _ => {
                            self.send_control(&method, params, action.resolve, action.reject, ctx);
                        }
                    },
                    ActionKind::OpenDocument { bytes, name } => {
                        self.handle_open(bytes, name, &action.resolve, &action.reject);
                    }
                    ActionKind::ExportDocument { format, params } => {
                        self.handle_export(&format, &params, &action.resolve, &action.reject);
                    }
                    ActionKind::Screenshot { view } => {
                        self.handle_screenshot(ctx, view.as_deref(), &action.resolve, &action.reject);
                    }
                    ActionKind::SetTheme { mode } => {
                        self.apply_theme_mode(ctx, mode);
                        resolve_ok(&action.resolve, &json!({ "theme": mode.as_str() }));
                    }
                    ActionKind::InspectDoc => {
                        self.handle_doc_inspect(&action.resolve, &action.reject);
                    }
                    ActionKind::InspectUi => {
                        self.send_control("ui.inspect", json!({}), action.resolve, action.reject, ctx);
                    }
                }
            }
        }

        fn apply_theme_mode(&mut self, ctx: &egui::Context, mode: ThemeMode) {
            self.host_ctx.theme = mode;
            self.applied_style = None;
            theme::sync_dom_theme(mode);
            theme::apply_theme(ctx, mode, &mut self.app.ui.dark);
            self.last_ui_dark = self.app.ui.dark;
            dispatch_host_event("theme", &json!({ "theme": mode.as_str() }));
            ctx.request_repaint();
        }

        fn handle_doc_inspect(&mut self, resolve: &Function, reject: &Function) {
            match self.app.session.execute("model.info", &json!({})) {
                Ok(info) => resolve_ok(
                    resolve,
                    &json!({
                        "ok": true,
                        "path": self.app.session.path,
                        "dirty": self.app.session.is_dirty(),
                        "nodes": self.app.session.model.nodes().len(),
                        "elements": self.app.session.model.elements().len(),
                        "info": info,
                    }),
                ),
                Err(e) => reject_err(reject, &e.to_string()),
            }
        }

        fn handle_screenshot(&mut self, ctx: &egui::Context, view: Option<&str>, resolve: &Function, reject: &Function) {
            if matches!(view, Some("3d" | "viewport")) {
                match self.app.render_png(1280, 800, 1.0) {
                    Ok((bytes, renderer)) => {
                        let b64 = encode_b64(&bytes);
                        resolve_ok(
                            resolve,
                            &json!({
                                "ok": true,
                                "width": 1280,
                                "height": 800,
                                "mimeType": "image/png",
                                "byteLength": bytes.len(),
                                "renderer": format!("{renderer:?}"),
                                "data": b64,
                                "pngBase64": b64,
                            }),
                        );
                    }
                    Err(e) => reject_err(reject, &e),
                }
                return;
            }

            let vpath = "/fogbreak/capture.png";
            let (tx, _rx) = std::sync::mpsc::channel();
            let req = ControlRequest::new(
                "ui.capture",
                json!({ "path": vpath, "width": 1280, "height": 800, "scale": 1 }),
                tx,
            );
            if let control::Outcome::Done(reply) = control::handle(&mut self.app, ctx, &req)
                && reply.get("ok").and_then(Value::as_bool) == Some(true)
                && let Ok(bytes) = fieldcraft_io::fs::read_capped(Path::new(vpath), 64 << 20)
            {
                let _ = fieldcraft_io::fs::remove(Path::new(vpath));
                let _ = fieldcraft_io::fs::take_writes();
                let b64 = encode_b64(&bytes);
                let width = reply.pointer("/result/width").cloned().unwrap_or_else(|| json!(1280));
                let height = reply.pointer("/result/height").cloned().unwrap_or_else(|| json!(800));
                resolve_ok(
                    resolve,
                    &json!({
                        "ok": true,
                        "width": width,
                        "height": height,
                        "mimeType": "image/png",
                        "byteLength": bytes.len(),
                        "data": b64,
                        "pngBase64": b64,
                    }),
                );
                return;
            }

            match self.app.render_png(1280, 800, 1.0) {
                Ok((bytes, renderer)) => {
                    let b64 = encode_b64(&bytes);
                    resolve_ok(
                        resolve,
                        &json!({
                            "ok": true,
                            "width": 1280,
                            "height": 800,
                            "mimeType": "image/png",
                            "byteLength": bytes.len(),
                            "renderer": format!("{renderer:?}"),
                            "data": b64,
                            "pngBase64": b64,
                        }),
                    );
                }
                Err(e) => reject_err(reject, &e),
            }
        }

        fn handle_open(&mut self, bytes: Vec<u8>, name: Option<String>, resolve: &Function, reject: &Function) {
            let safe = sanitize_filename(name.as_deref(), "model.fieldcraft");
            let ext = safe.rsplit('.').next().unwrap_or("fieldcraft").to_ascii_lowercase();
            let vpath = format!("/fogbreak/import/{safe}");

            if ext == "json" {
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(script) => match self.app.run_script(&script) {
                        Ok(()) => {
                            self.app.prompt = None;
                            let detail = json!({
                                "ok": true,
                                "name": safe,
                                "nodes": self.app.session.model.nodes().len(),
                                "elements": self.app.session.model.elements().len(),
                            });
                            dispatch_host_event("open", &detail);
                            resolve_ok(resolve, &detail);
                        }
                        Err(e) => reject_err(reject, &e),
                    },
                    Err(e) => reject_err(reject, &format!("invalid JSON script: {e}")),
                }
                return;
            }

            if let Err(e) = fieldcraft_io::fs::insert(Path::new(&vpath), bytes) {
                reject_err(reject, &e.to_string());
                return;
            }

            let res = match Kind::of(&safe) {
                Some(Kind::Model) => self.app.run("file.open", json!({ "path": vpath })),
                Some(Kind::Design) => self.app.run("geometry.open", json!({ "path": vpath, "model": "new" })),
                Some(Kind::Mesh) => self.app.run("geometry.import.mesh", json!({ "path": vpath })),
                Some(Kind::Orphan) => self.app.run("mesh.import.orphan", json!({ "path": vpath })),
                None if ext == "inp" => self.app.run("deck.read", json!({ "format": "abaqus", "path": vpath })),
                None => self.app.run("file.open", json!({ "path": vpath })),
            };

            match res {
                Ok(result) => {
                    self.app.prompt = None;
                    let detail = json!({
                        "ok": true,
                        "name": safe,
                        "path": self.app.session.path,
                        "nodes": self.app.session.model.nodes().len(),
                        "elements": self.app.session.model.elements().len(),
                        "result": result,
                    });
                    dispatch_host_event("open", &detail);
                    resolve_ok(resolve, &detail);
                }
                Err(e) => reject_err(reject, &e),
            }
        }

        fn handle_export(&mut self, format: &str, params: &Value, resolve: &Function, reject: &Function) {
            if format == "png" {
                match self.app.render_png(1280, 800, 1.0) {
                    Ok((bytes, _)) => {
                        let base = self
                            .app
                            .session
                            .path
                            .as_deref()
                            .and_then(|p| p.rsplit(['/', '\\']).next())
                            .unwrap_or("model");
                        let filename = format!("{}.png", export_slug(base));
                        let out = json!({
                            "filename": filename,
                            "mimeType": "image/png",
                            "byteLength": bytes.len(),
                            "data": encode_b64(&bytes),
                        });
                        dispatch_host_event("save", &json!({ "filename": filename, "byteLength": bytes.len() }));
                        resolve_ok(resolve, &out);
                    }
                    Err(e) => reject_err(reject, &e),
                }
                return;
            }

            let raw_name = self
                .app
                .session
                .path
                .as_deref()
                .and_then(|p| p.rsplit(['/', '\\']).next())
                .and_then(|n| n.split('.').next())
                .unwrap_or("model");
            let stem = export_slug(raw_name);

            let (filename, ext, cmd, cmd_params) = match format {
                "fieldcraft" => {
                    let fname = format!("{stem}.fieldcraft");
                    let vpath = format!("/fogbreak/export/{fname}");
                    (fname, "fieldcraft", "file.save_as", json!({ "path": vpath }))
                }
                "abaqus" | "inp" => {
                    let fname = format!("{stem}.inp");
                    let vpath = format!("/fogbreak/export/{fname}");
                    (fname, "inp", "deck.write", json!({ "format": "abaqus", "path": vpath }))
                }
                "nastran" | "bdf" => {
                    let fname = format!("{stem}.bdf");
                    let vpath = format!("/fogbreak/export/{fname}");
                    (fname, "bdf", "deck.write", json!({ "format": "nastran", "path": vpath }))
                }
                "lsdyna" | "k" => {
                    let fname = format!("{stem}.k");
                    let vpath = format!("/fogbreak/export/{fname}");
                    (fname, "k", "deck.write", json!({ "format": "lsdyna", "path": vpath }))
                }
                "stl" => {
                    let fname = format!("{stem}.stl");
                    let vpath = format!("/fogbreak/export/{fname}");
                    (fname, "stl", "mesh.export.stl", json!({ "path": vpath }))
                }
                "vtu" => {
                    let fname = format!("{stem}.vtu");
                    let vpath = format!("/fogbreak/export/{fname}");
                    (fname, "vtu", "results.export.vtu", json!({ "path": vpath }))
                }
                "csv" => {
                    let fname = format!("{stem}.csv");
                    let vpath = format!("/fogbreak/export/{fname}");
                    let what = params.get("what").and_then(Value::as_str).unwrap_or("reactions");
                    (fname, "csv", "results.export.csv", json!({ "what": what, "path": vpath }))
                }
                other => {
                    reject_err(reject, &format!("unsupported export format `{other}`"));
                    return;
                }
            };

            let vpath = format!("/fogbreak/export/{filename}");
            match self.app.session.execute(cmd, &cmd_params) {
                Ok(_) => match fieldcraft_io::fs::read_capped(Path::new(&vpath), 256 << 20) {
                    Ok(bytes) => {
                        let _ = fieldcraft_io::fs::remove(Path::new(&vpath));
                        let _ = fieldcraft_io::fs::take_writes();
                        let out = json!({
                            "filename": filename,
                            "mimeType": mime_for_format(ext),
                            "byteLength": bytes.len(),
                            "data": encode_b64(&bytes),
                        });
                        dispatch_host_event("save", &json!({ "filename": filename, "byteLength": bytes.len() }));
                        resolve_ok(resolve, &out);
                    }
                    Err(e) => reject_err(reject, &e.to_string()),
                },
                Err(e) => reject_err(reject, &e.to_string()),
            }
        }

        fn flush_control_replies(&mut self) {
            let mut remaining = Vec::with_capacity(self.pending_replies.len());
            for pending in self.pending_replies.drain(..) {
                match pending.rx.try_recv() {
                    Ok(reply) => {
                        if reply.get("ok").and_then(Value::as_bool) == Some(true) {
                            let result = reply.get("result").cloned().unwrap_or(Value::Null);
                            resolve_ok(&pending.resolve, &result);
                        } else {
                            let msg = reply
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("control request failed");
                            reject_err(&pending.reject, msg);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => remaining.push(pending),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        reject_err(&pending.reject, "control reply channel disconnected");
                    }
                }
            }
            self.pending_replies = remaining;
        }
    }

    struct FieldSliceView {
        shared: Rc<RefCell<SharedField>>,
        slot: Rc<RefCell<SliceSlot>>,
        handle_id: String,
    }

    impl SliceApp for FieldSliceView {
        fn engine_id(&self) -> &'static str {
            host_bridge::ENGINE_ID
        }

        fn panel_slice(&self) -> PanelSlice {
            self.slot.borrow().panel_slice
        }

        fn set_panel_slice(&mut self, slice: PanelSlice) {
            self.slot.borrow_mut().panel_slice = slice;
        }

        fn embedded_chrome(&self) -> bool {
            self.slot.borrow().embedded_chrome
        }

        fn set_embedded_chrome(&mut self, embedded: bool) {
            self.slot.borrow_mut().embedded_chrome = embedded;
        }

        fn hit_test(&self, query: &HitTestBox) -> HitTestResult {
            let shared = self.shared.borrow();
            host_bridge::hit_test_field(&shared.app.session, self.panel_slice(), query)
        }

        fn readback_receipt(&self, verb: &str) -> ReadbackVerifiedReceipt {
            let shared = self.shared.borrow();
            host_bridge::readback_receipt_field(&shared.app.session, shared.app.session.revision(), verb)
        }
    }

    impl FieldSliceView {
        fn draw_embedded_full(app: &mut ModelApp, ui: &mut egui::Ui) {
            app.ui.status_bar = false;
            toolbar::toolbar(app, ui);
            let rest = ui.available_rect_before_wrap();
            let mut over = ui.new_child(egui::UiBuilder::new().id_salt("fc_embedded_cards").max_rect(rest));
            let view = over.available_rect_before_wrap();
            if app.ui.show_tree {
                browser::browser(app, &mut over);
            }
            context::panel(app, &mut over);
            let mut vp = ui.new_child(egui::UiBuilder::new().id_salt("fc_embedded_view").max_rect(view));
            viewport::show(app, &mut vp);
        }

        fn draw_layers(app: &mut ModelApp, ui: &mut egui::Ui) {
            ui.heading("Simulation Layers");
            ui.separator();
            ui.checkbox(&mut app.ui.show_geometry, "Geometry");
            ui.checkbox(&mut app.ui.show_mesh, "Finite Element Mesh");
            ui.checkbox(&mut app.ui.show_nodes, "Nodes");
            ui.checkbox(&mut app.ui.show_loads, "Loads & BCs");
            ui.checkbox(&mut app.ui.show_interactions, "Interactions");
            ui.separator();
            let model = &app.session.model;
            ui.label(format!(
                "Nodes: {} | Elements: {} | BCs: {} | Loads: {}",
                model.nodes().len(),
                model.elements().len(),
                model.boundary_conditions().len(),
                model.loads().len()
            ));
        }

        fn draw_inspector(app: &mut ModelApp, ui: &mut egui::Ui) {
            ui.heading("Inspector");
            ui.separator();
            let model = &app.session.model;
            ui.label(format!("Nodes: {}", model.nodes().len()));
            ui.label(format!("Elements: {}", model.elements().len()));
            ui.label(format!("Sets: {}", model.sets().len()));
            ui.label(format!("Boundary Conditions: {}", model.boundary_conditions().len()));
            ui.label(format!("Loads: {}", model.loads().len()));
            ui.label(format!("Steps: {}", model.steps().len()));
            ui.separator();
            context::panel(app, ui);
        }
    }

    impl eframe::App for FieldSliceView {
        fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
            if !host_bridge::is_handle_mounted(&self.handle_id) {
                raw.events.clear();
                return;
            }
            let rect = raw.screen_rect.unwrap_or_else(|| ctx.content_rect());
            let dpr = raw.pixels_per_point.unwrap_or_else(|| ctx.pixels_per_point());
            host_bridge::update_viewport_input(
                &self.handle_id,
                rect.width().max(1.0),
                rect.height().max(1.0),
                dpr.max(1.0),
                raw.focused,
            );
            if matches!(self.panel_slice(), PanelSlice::Full | PanelSlice::Viewport) {
                self.shared.borrow_mut().app.raw_input_hook(ctx, raw);
            }
        }

        fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            if !host_bridge::is_handle_mounted(&self.handle_id) {
                return;
            }
            let is_primary = self.panel_slice() == PanelSlice::Full || !host_bridge::has_full_mount();
            let mut shared = self.shared.borrow_mut();
            if is_primary {
                shared.drain_actions(ctx);
                shared.app.logic(ctx);
                shared.flush_control_replies();

                if shared.app.ui.dark != shared.last_ui_dark {
                    shared.last_ui_dark = shared.app.ui.dark;
                    let mode = if shared.app.ui.dark { ThemeMode::Dark } else { ThemeMode::Light };
                    shared.host_ctx.theme = mode;
                    shared.applied_style = None;
                    theme::sync_dom_theme(mode);
                    dispatch_host_event("theme", &json!({ "theme": mode.as_str() }));
                }

                let dirty = shared.app.session.is_dirty();
                if dirty != shared.last_dirty {
                    shared.last_dirty = dirty;
                    shared.host_ctx.dirty = dirty;
                    dispatch_host_event("dirty", &json!({ "dirty": dirty }));
                }

                if !shared.ready_emitted {
                    shared.ready_emitted = true;
                    dispatch_host_event("ready", &build_ready_detail(&shared.host_ctx));
                }
            }

            let style_key = (shared.host_ctx.theme, shared.app.ui.dark);
            if shared.applied_style != Some(style_key) {
                let target_mode = shared.host_ctx.theme;
                theme::apply_theme(ctx, target_mode, &mut shared.app.ui.dark);
                shared.last_ui_dark = shared.app.ui.dark;
                shared.applied_style = Some((shared.host_ctx.theme, shared.app.ui.dark));
            }
        }

        fn persist_egui_memory(&self) -> bool {
            false
        }

        fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
            if !host_bridge::is_handle_mounted(&self.handle_id) {
                return;
            }
            let slice = self.panel_slice();
            let embedded = self.embedded_chrome();
            let mut shared = self.shared.borrow_mut();
            match slice {
                PanelSlice::Full => {
                    if theme::chrome_config(embedded).suppress_native_menus() {
                        Self::draw_embedded_full(&mut shared.app, ui);
                    } else {
                        shared.app.ui(ui);
                    }
                }
                PanelSlice::Viewport => viewport::show(&mut shared.app, ui),
                PanelSlice::Outliner => browser::browser(&mut shared.app, ui),
                PanelSlice::Inspector => Self::draw_inspector(&mut shared.app, ui),
                PanelSlice::Toolbar => toolbar::toolbar(&mut shared.app, ui),
                PanelSlice::Layers => Self::draw_layers(&mut shared.app, ui),
                _ => Self::draw_embedded_full(&mut shared.app, ui),
            }
        }
    }

    fn ensure_logger() {
        LOGGER_INIT.get_or_init(|| {
            eframe::WebLogger::init(log::LevelFilter::Info).ok();
            capture_app_shortcuts();
        });
    }

    fn get_or_create_shared_app(cc: &eframe::CreationContext<'_>, dark: bool) -> Rc<RefCell<SharedField>> {
        if let Some(existing) = SHARED_APP.with(|cell| cell.borrow().clone()) {
            return existing;
        }
        let shared = Rc::new(RefCell::new(SharedField::new(cc, dark)));
        SHARED_APP.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&shared)));
        shared
    }

    async fn start_slice_runner(
        canvas: web_sys::HtmlCanvasElement,
        slot: Rc<RefCell<SliceSlot>>,
        opts: MountOptions,
    ) -> Result<(), String> {
        let existing = host_bridge::wgpu_setup_existing(&canvas, query().contains("webgl")).await?;
        let mut options = eframe::WebOptions {
            depth_buffer: DEPTH_BITS,
            ..Default::default()
        };
        options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::Existing(existing);

        let runner = eframe::WebRunner::new();
        slot.borrow_mut().runner = Some(runner.clone());

        let handle_id = slot.borrow().handle_id.clone();
        let slot_for_cb = Rc::clone(&slot);
        runner
            .start(
                canvas,
                options,
                Box::new(move |cc| {
                    let shared = get_or_create_shared_app(cc, opts.dark);
                    slot_for_cb.borrow_mut().ctx = Some(cc.egui_ctx.clone());
                    Ok(Box::new(FieldSliceView {
                        shared,
                        slot: slot_for_cb,
                        handle_id,
                    }))
                }),
            )
            .await
            .map_err(|e| e.as_string().unwrap_or_else(|| format!("{e:?}")))
    }

    fn build_mount_handle(slot: Rc<RefCell<SliceSlot>>, opts: MountOptions) -> Object {
        let handle_obj = Object::new();
        let handle_id = slot.borrow().handle_id.clone();
        let _ = Reflect::set(&handle_obj, &"handleId".into(), &JsValue::from_str(&handle_id));
        let _ = Reflect::set(&handle_obj, &"engineId".into(), &JsValue::from_str(host_bridge::ENGINE_ID));
        let _ = Reflect::set(&handle_obj, &"wgpuSetup".into(), &JsValue::from_str("existing"));
        let _ = Reflect::set(&handle_obj, &"requiresCoopCoep".into(), &JsValue::from_bool(false));
        let _ = Reflect::set(&handle_obj, &"fontSans".into(), &JsValue::from_str(FONT_FAMILY_SANS));
        host_bridge::set_handle_slice(&handle_obj, opts.panel_slice);
        host_bridge::set_handle_state(&handle_obj, MountLifecycleState::Mounted);

        // park()
        {
            let h_id = handle_id.clone();
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn() -> Promise>::new(move || {
                let _ = host_bridge::registry_park(&h_id);
                host_bridge::set_handle_state(&h_obj, MountLifecycleState::Parked);
                if let Some(runner) = s_ref.borrow_mut().runner.take() {
                    runner.destroy();
                }
                future_to_promise(async { Ok(JsValue::UNDEFINED) })
            });
            let _ = Reflect::set(&handle_obj, &"park".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // resume(canvas?)
        {
            let h_id = handle_id.clone();
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let base_opts = opts.clone();
            let f = Closure::<dyn Fn(JsValue) -> Promise>::new(move |maybe_canvas: JsValue| {
                let h_id = h_id.clone();
                let h_obj = h_obj.clone();
                let s_ref = Rc::clone(&s_ref);
                let mut r_opts = base_opts.clone();
                r_opts.panel_slice = s_ref.borrow().panel_slice;
                r_opts.embedded_chrome = s_ref.borrow().embedded_chrome;
                future_to_promise(async move {
                    let canvas = if !maybe_canvas.is_undefined() && !maybe_canvas.is_null() {
                        let c = maybe_canvas
                            .dyn_into::<web_sys::HtmlCanvasElement>()
                            .map_err(|_| JsValue::from_str("resume(canvas) requires an HTMLCanvasElement"))?;
                        host_bridge::check_not_iframe(Some(&c)).map_err(|e| JsValue::from_str(&e))?;
                        s_ref.borrow_mut().canvas = c.clone();
                        c
                    } else {
                        s_ref.borrow().canvas.clone()
                    };
                    host_bridge::stamp_canvas_attrs(&canvas, &h_id, &r_opts);
                    let _ = host_bridge::registry_resume(&h_id);
                    start_slice_runner(canvas, s_ref, r_opts)
                        .await
                        .map_err(|e| JsValue::from_str(&e))?;
                    host_bridge::set_handle_state(&h_obj, MountLifecycleState::Mounted);
                    Ok(JsValue::UNDEFINED)
                })
            });
            let _ = Reflect::set(&handle_obj, &"resume".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // resize(widthPx, heightPx, devicePixelRatio?)
        {
            let h_id = handle_id.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(f32, f32, JsValue)>::new(move |w: f32, h: f32, dpr_val: JsValue| {
                let dpr = dpr_val.as_f64().map_or(1.0, |v| v as f32).max(1.0);
                let _ = host_bridge::registry_resize(&h_id, w, h, dpr);
                let slot_b = s_ref.borrow();
                if w > 0.0 && h > 0.0 {
                    slot_b.canvas.set_width((w * dpr).round() as u32);
                    slot_b.canvas.set_height((h * dpr).round() as u32);
                }
                if let Some(ctx) = &slot_b.ctx {
                    ctx.request_repaint();
                }
            });
            let _ = Reflect::set(&handle_obj, &"resize".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // setPanelSlice(slice)
        {
            let h_id = handle_id.clone();
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(String)>::new(move |slice_str: String| {
                if let Some(parsed) = PanelSlice::parse(&slice_str) {
                    let _ = host_bridge::registry_set_slice(&h_id, parsed);
                    let mut slot_b = s_ref.borrow_mut();
                    slot_b.panel_slice = parsed;
                    let _ = slot_b.canvas.set_attribute("data-panel-slice", parsed.as_str());
                    host_bridge::set_handle_slice(&h_obj, parsed);
                    if let Some(ctx) = &slot_b.ctx {
                        ctx.request_repaint();
                    }
                }
            });
            let _ = Reflect::set(&handle_obj, &"setPanelSlice".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // execute(command, params)
        {
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |cmd: String, params: JsValue| {
                let Some(ctx) = s_ref.borrow().ctx.clone() else {
                    return Promise::reject(&JsValue::from_str("MountHandle viewport context is not active"));
                };
                let Some(shared) = SHARED_APP.with(|cell| cell.borrow().clone()) else {
                    return Promise::reject(&JsValue::from_str("Fogbreak Field app is not initialized"));
                };
                let queue = Rc::clone(&shared.borrow().queue);
                host_bridge::enqueue_promise(
                    &queue,
                    &ctx,
                    ActionKind::ExecuteCommand {
                        cmd,
                        params: host_bridge::js_to_json(&params),
                    },
                )
            });
            let _ = Reflect::set(&handle_obj, &"execute".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // rpc(method, params)
        {
            let h_id = handle_id.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn(String, JsValue) -> Promise>::new(move |method: String, params: JsValue| {
                let Some(ctx) = s_ref.borrow().ctx.clone() else {
                    return Promise::reject(&JsValue::from_str("MountHandle viewport context is not active"));
                };
                let Some(shared) = SHARED_APP.with(|cell| cell.borrow().clone()) else {
                    return Promise::reject(&JsValue::from_str("Fogbreak Field app is not initialized"));
                };
                let mut p = host_bridge::js_to_json(&params);
                if let Some(obj) = p.as_object_mut() {
                    obj.entry("handleId").or_insert_with(|| Value::String(h_id.clone()));
                    if !obj.contains_key("panelSlice") && !obj.contains_key("panel_slice") {
                        obj.insert(
                            "panelSlice".to_string(),
                            Value::String(s_ref.borrow().panel_slice.as_str().to_string()),
                        );
                    }
                }
                let queue = Rc::clone(&shared.borrow().queue);
                host_bridge::dispatch_field_rpc(&queue, &ctx, method, p)
            });
            let _ = Reflect::set(&handle_obj, &"rpc".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        // dispose()
        {
            let h_id = handle_id;
            let h_obj = handle_obj.clone();
            let s_ref = Rc::clone(&slot);
            let f = Closure::<dyn Fn() -> Promise>::new(move || {
                let _ = host_bridge::registry_dispose(&h_id);
                host_bridge::set_handle_state(&h_obj, MountLifecycleState::Disposed);
                if let Some(runner) = s_ref.borrow_mut().runner.take() {
                    runner.destroy();
                }
                future_to_promise(async { Ok(JsValue::UNDEFINED) })
            });
            let _ = Reflect::set(&handle_obj, &"dispose".into(), f.as_ref().unchecked_ref());
            f.forget();
        }

        handle_obj
    }

    pub fn mount_canvas(canvas: web_sys::HtmlCanvasElement, opts: JsValue) -> Promise {
        ensure_logger();
        future_to_promise(async move {
            host_bridge::check_not_iframe(Some(&canvas)).map_err(|e| JsValue::from_str(&e))?;
            let default_dark = theme::initial_theme_mode().is_dark();
            let mount_opts = host_bridge::parse_mount_options(&opts, default_dark);
            let rec = host_bridge::register_mount(&mount_opts);
            host_bridge::stamp_canvas_attrs(&canvas, &rec.handle_id, &mount_opts);

            let slot = Rc::new(RefCell::new(SliceSlot {
                handle_id: rec.handle_id.clone(),
                panel_slice: mount_opts.panel_slice,
                embedded_chrome: mount_opts.embedded_chrome,
                canvas: canvas.clone(),
                runner: None,
                ctx: None,
            }));

            start_slice_runner(canvas, Rc::clone(&slot), mount_opts.clone())
                .await
                .map_err(|e| JsValue::from_str(&e))?;

            let handle_obj = build_mount_handle(slot, mount_opts);
            Ok(handle_obj.into())
        })
    }

    pub fn start() {
        ensure_logger();
        if let Some(canvas) = host_bridge::find_auto_mount_canvas() {
            let _ = mount_canvas(canvas, JsValue::UNDEFINED);
        }
    }

    fn capture_app_shortcuts() {
        let Some(window) = web_sys::window() else { return };
        let on_key = Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(|e: web_sys::KeyboardEvent| {
            let ctrl = e.ctrl_key() || e.meta_key();
            let k = e.key().to_ascii_lowercase();
            let taken = (ctrl && ["s", "o", "d", "a", "z", "y", "e"].contains(&k.as_str())) || k == "f5";
            if taken {
                e.prevent_default();
            }
        });
        let options = web_sys::AddEventListenerOptions::new();
        options.set_capture(true);
        if let Err(e) = window.add_event_listener_with_callback_and_add_event_listener_options(
            "keydown",
            on_key.as_ref().unchecked_ref(),
            &options,
        ) {
            log::warn!("couldn't capture shortcuts: {e:?}");
        }
        on_key.forget();
    }

    fn query() -> String {
        web_sys::window().and_then(|w| w.location().search().ok()).unwrap_or_default()
    }

    fn sample_in_query(query: &str) -> Option<String> {
        let first = fieldcraft_engine::sample::SAMPLES.first().map_or("", |s| s.name);
        query.trim_start_matches('?').split('&').find_map(|kv| {
            let (key, value) = kv.split_once('=').unwrap_or((kv, ""));
            (key == "sample").then(|| if value.is_empty() { first } else { value }.to_string())
        })
    }
}
