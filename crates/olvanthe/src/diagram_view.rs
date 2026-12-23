//! The ER diagram over the whole window (DB-6, docs/design/diagram/mockup.html).
//! Opened from Database details; Esc or × closes it. View only: it never
//! changes the schema.
//!
//! The map is painted on one canvas (frames, lines, tables, text), so even
//! thousands of tables pan and zoom smoothly; the controls around it are
//! ordinary elements.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{h_flex, v_flex, Disableable, Icon, Selectable, Sizable};
use gpui_kit::prelude::*;
use gpui_kit::*;
use olv_core::{Engine, Environment};
use olv_drivers::{DriverError, TableKind};

use super::details_tab::{Place, Target};
use super::{button, env_word, SharedSession, Workspace};
use crate::colors;
use crate::colors::type_scale as ts;
use crate::diagram::*;
use crate::diagram::Scene;
use crate::menu_state::Tip as Tooltip;
use crate::icons;
use crate::io;

const TOP: f32 = 40.;
const BOT: f32 = 30.;

/// How far an animation is, 0 to 1 (tests skip to the end).
fn prog(now: Instant, start: Instant, dur: f32) -> f32 {
    if cfg!(test) {
        return 1.;
    }
    now.duration_since(start).as_secs_f32() * 1000. / dur
}

/// Detail comes in as you zoom, like a map: far out only the schemas and
/// their tables as colour bars; closer, the lines in each schema; closer
/// still, the lines between schemas; then names (TEXT_AT), then columns.
const EDGES_FROM: (f32, f32) = (0.16, 0.26);
const XLINES_FROM: (f32, f32) = (0.22, 0.34);

/// 0 below `a`, 1 above `b`, smooth in between.
fn ramp(s: f32, (a, b): (f32, f32)) -> f32 {
    let k = ((s - a) / (b - a)).clamp(0., 1.);
    k * k * (3. - 2. * k)
}

fn ease(k: f32) -> f32 {
    1. - (1. - k.clamp(0., 1.)).powi(3)
}

// ---- colours ----------------------------------------------------------

fn mix(a: Rgba, b: Rgba, k: f32) -> Rgba {
    Rgba { r: a.r + (b.r - a.r) * k, g: a.g + (b.g - a.g) * k, b: a.b + (b.b - a.b) * k, a: 1. }
}

fn with_a(c: Rgba, a: f32) -> Hsla {
    let mut h: Hsla = c.into();
    h.a *= a;
    h
}

/// A schema colour laid over the page at `k`.
fn tint(hue: u32, k: f32) -> Rgba {
    let k = if colors::is_light() { k } else { (k * 1.5).min(1.) };
    mix(colors::bg_base(), rgb(hue), k)
}

/// A schema frame's ground: the schema colour, well faded.
fn frame_fill(hue: u32) -> Rgba {
    tint(hue, if colors::is_light() { 0.09 } else { 0.07 })
}

fn line2() -> Rgba {
    mix(colors::bg_base(), colors::border(), 0.6)
}

fn box_border() -> Rgba {
    mix(colors::border(), colors::text_muted(), 0.25)
}

fn focus_soft() -> Rgba {
    mix(colors::bg_base(), colors::focus(), 0.14)
}

fn edge_ink() -> Rgba {
    mix(colors::bg_base(), colors::text_muted(), 0.78)
}

// ---- state -----------------------------------------------------------

enum Phase {
    Reading,
    Laying(usize),
    Ready,
    Failed(String),
}

#[derive(Clone, Copy)]
struct Cam {
    s: f32,
    tx: f32,
    ty: f32,
}

struct CamAnim {
    a: Cam,
    b: Cam,
    start: Instant,
    dur: f32,
}

struct Morph {
    from: f32,
    to: f32,
    start: Instant,
    anchor: Option<usize>,
    free: bool,
}

struct Tween {
    from: Vec<Option<Pt>>,
    start: Instant,
    k: f32,
}

struct FocusSt {
    view: Cam,
    depth: usize,
    center: usize,
    scene: Scene,
}

struct Drag {
    at: Point<Pixels>,
    moved: bool,
    node: Option<usize>,
    click: Option<usize>,
    o: (f32, f32),
    m: M,
    p0: Pt,
}

struct Toast {
    text: SharedString,
    undo: Option<Moves>,
    id: u64,
}

pub(crate) struct DiagramView {
    place: Place,
    session: SharedSession,
    ws: WeakEntity<Workspace>,
    focus: FocusHandle,
    phase: Phase,
    model: Rc<Model>,
    graph: Rc<Graph>,
    opts: Opts,
    main: Scene,
    focus_st: Option<FocusSt>,
    moves: Rc<RefCell<Moves>>,
    /// "Move tables": on, dragging a table moves it; off, every drag pans.
    can_move: Rc<Cell<bool>>,
    s: f32,
    tx: f32,
    ty: f32,
    t: f32,
    mode: M,
    morph: Option<Morph>,
    cam: Option<CamAnim>,
    tween: Option<Tween>,
    pivot: Option<Pt>,
    sel: Option<usize>,
    hl: Option<usize>,
    xl_on: Option<usize>,
    drag: Option<Drag>,
    fitted: bool,
    /// The map's area on screen, from the last paint.
    vp: Rc<Cell<Bounds<Pixels>>>,
    mini: Rc<Cell<Bounds<Pixels>>>,
    mini_drag: bool,
    /// The hovered table and its link card on screen: the pointer may cross
    /// from one to the other without the card going away.
    stub_zone: Rc<Cell<Option<Bounds<Pixels>>>>,
    find: Entity<InputState>,
    sug: Vec<usize>,
    sug_ix: usize,
    show_open: bool,
    info_open: bool,
    info_at: Option<Instant>,
    pulse_at: Option<Instant>,
    toast: Option<Toast>,
    toast_n: u64,
    /// Lines between schemas, as last laid out (for pointing at them).
    xlines: Vec<XLine>,
    gen: u64,
    _subs: Vec<Subscription>,
}

impl Focusable for DiagramView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DiagramView {
    pub(crate) fn new(
        place: Place,
        session: SharedSession,
        moves: Rc<RefCell<Moves>>,
        can_move: Rc<Cell<bool>>,
        ws: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let find = cx.new(|cx| InputState::new(window, cx).placeholder("Find a table"));
        let sub = cx.subscribe_in(&find, window, |this, _, ev: &InputEvent, window, cx| match ev {
            InputEvent::Change => {
                let q = this.find.read(cx).value().to_string();
                this.sug = this.model.find(&q);
                this.sug_ix = 0;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.pick_sug(this.sug_ix, window, cx),
            _ => {}
        });
        let mut v = Self {
            place,
            session,
            ws,
            focus: cx.focus_handle(),
            phase: Phase::Reading,
            model: Rc::new(Model::default()),
            graph: Rc::new(Graph::default()),
            opts: Opts::default(),
            main: Scene::default(),
            focus_st: None,
            moves,
            can_move,
            s: 1.,
            tx: 0.,
            ty: 0.,
            t: 0.,
            mode: M::Pill,
            morph: None,
            cam: None,
            tween: None,
            pivot: None,
            sel: None,
            hl: None,
            xl_on: None,
            drag: None,
            fitted: false,
            vp: Rc::new(Cell::new(Bounds::default())),
            mini: Rc::new(Cell::new(Bounds::default())),
            mini_drag: false,
            stub_zone: Rc::new(Cell::new(None)),
            find,
            sug: Vec::new(),
            sug_ix: 0,
            show_open: false,
            info_open: false,
            info_at: None,
            pulse_at: None,
            toast: None,
            toast_n: 0,
            xlines: Vec::new(),
            gen: 0,
            _subs: vec![sub],
        };
        v.load(cx);
        v
    }

    fn home(&self) -> String {
        self.place.database.clone().unwrap_or_else(|| "main".into())
    }

    /// Reads the schema, then lays it out away from the window.
    pub(crate) fn load(&mut self, cx: &mut Context<Self>) {
        self.gen += 1;
        let gen = self.gen;
        self.phase = Phase::Reading;
        self.fitted = false;
        let session = self.session.clone();
        let pending = io::spawn(async move {
            let mut s = session.lock().await;
            let model = s.schema_model().await?;
            let reads = s.view_reads().await.unwrap_or_default();
            let stats = s.table_stats(None).await.unwrap_or_default();
            Ok::<_, DriverError>((model, reads, stats))
        });
        let home = self.home();
        let opts = self.opts;
        let moves = self.moves.borrow().clone();
        cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let res = pending.wait(&executor).await;
            let (tables, reads, stats) = match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.gen == gen {
                            this.phase = Phase::Failed(e.message);
                            cx.notify();
                        }
                    });
                    return;
                }
                Err(e) => {
                    let _ = this.update(cx, |this, cx| {
                        if this.gen == gen {
                            this.phase = Phase::Failed(e);
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let n = tables.iter().filter(|(t, _)| t.kind == TableKind::Table).count();
            let _ = this.update(cx, |this, cx| {
                if this.gen == gen {
                    this.phase = Phase::Laying(n);
                    cx.notify();
                }
            });
            let laid = cx
                .background_spawn(async move {
                    let model = Model::build(tables, reads, stats, &home);
                    let graph = Graph::build(&model, &opts);
                    let main = build_main(&model, &graph, &opts, &moves);
                    (model, graph, main)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.gen != gen {
                    return;
                }
                let (model, graph, main) = laid;
                this.model = Rc::new(model);
                this.graph = Rc::new(graph);
                this.main = main;
                this.focus_st = None;
                this.sel = None;
                this.hl = None;
                this.phase = Phase::Ready;
                this.fitted = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ---- positions ------------------------------------------------------

    fn lay(&self) -> &Scene {
        self.focus_st.as_ref().map(|f| &f.scene).unwrap_or(&self.main)
    }

    fn lay_mut(&mut self) -> &mut Scene {
        match &mut self.focus_st {
            Some(f) => &mut f.scene,
            None => &mut self.main,
        }
    }

    fn in_focus(&self) -> bool {
        self.focus_st.is_some()
    }

    fn base_pos(&self, id: usize) -> Option<Pt> {
        let l = self.lay();
        let (a, b) = (l.pill.pos.get(id).copied().flatten()?, l.card.pos.get(id).copied().flatten()?);
        Some(pt(lerp(a.x, b.x, self.t), lerp(a.y, b.y, self.t)))
    }

    fn cur_pos(&self, id: usize) -> Option<Pt> {
        let p = self.base_pos(id)?;
        match &self.tween {
            Some(tw) => match tw.from.get(id).copied().flatten() {
                Some(f) => Some(pt(lerp(f.x, p.x, tw.k), lerp(f.y, p.y, tw.k))),
                None => Some(p),
            },
            None => Some(p),
        }
    }

    fn cur_h(&self, id: usize) -> f32 {
        lerp(PH, card_h(&self.model.nodes[id], &self.opts), self.t)
    }

    fn shown_ids(&self) -> Vec<usize> {
        let l = self.lay();
        (0..self.model.nodes.len()).filter(|&i| l.pill.pos[i].is_some()).collect()
    }

    fn vp_size(&self) -> (f32, f32) {
        let b = self.vp.get();
        (f32::from(b.size.width).max(1.), f32::from(b.size.height).max(1.))
    }

    // ---- camera ---------------------------------------------------------

    fn box_of(&self, m: M, ids: &[usize]) -> Rect {
        let l = self.lay().lay(m);
        let (mut x1, mut y1, mut x2, mut y2) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &id in ids {
            let Some(p) = l.pos[id] else { continue };
            let h = match m {
                M::Pill => PH,
                M::Card => card_h(&self.model.nodes[id], &self.opts),
            };
            x1 = x1.min(p.x);
            y1 = y1.min(p.y);
            x2 = x2.max(p.x + W);
            y2 = y2.max(p.y + h);
        }
        if x1 > x2 {
            return Rect { x: 0., y: 0., w: 1., h: 1. };
        }
        Rect { x: x1, y: y1, w: x2 - x1, h: y2 - y1 }
    }

    fn fit_view(&self, b: Rect, pad: f32, max: f32, right: f32) -> Cam {
        let (vw, vh) = self.vp_size();
        let vw = (vw - right).max(1.);
        let s = ((vw - 2. * pad) / b.w.max(1.)).min((vh - TOP - BOT) / b.h.max(1.)).clamp(0.03, max);
        Cam { s, tx: (vw - b.w * s) / 2. - b.x * s, ty: TOP + (vh - TOP - BOT - b.h * s) / 2. - b.y * s }
    }

    fn fit_for(&self, ids: &[usize], right: f32, frames: bool) -> Cam {
        let grow = |b: Rect| if frames { Rect { x: b.x - 44., y: b.y - 60., w: b.w + 88., h: b.h + 104. } } else { b };
        let v = self.fit_view(grow(self.box_of(M::Pill, ids)), 24., CARD_AT - 0.01, right);
        if v.s < CARD_AT - 0.01 {
            return v;
        }
        let c = self.fit_view(grow(self.box_of(M::Card, ids)), 24., 1.1, right);
        if c.s >= CARD_AT { c } else { v }
    }

    fn anim_to(&mut self, b: Cam, dur: f32) {
        self.cam = Some(CamAnim { a: Cam { s: self.s, tx: self.tx, ty: self.ty }, b, start: Instant::now(), dur });
    }

    fn fit_all(&mut self, animate: bool) {
        let ids = self.shown_ids();
        let v = self.fit_for(&ids, 0., !self.in_focus());
        if animate {
            self.anim_to(v, 380.);
        } else {
            self.cam = None;
            self.morph = None;
            self.s = v.s;
            self.tx = v.tx;
            self.ty = v.ty;
            self.mode = if self.s >= CARD_AT { M::Card } else { M::Pill };
            self.t = if self.mode == M::Card { 1. } else { 0. };
        }
    }

    fn zoom_at(&mut self, mx: f32, my: f32, f: f32) {
        let ns = (self.s * f).clamp(0.03, 2.);
        let (wx, wy) = ((mx - self.tx) / self.s, (my - self.ty) / self.s);
        self.s = ns;
        self.tx = mx - wx * ns;
        self.ty = my - wy * ns;
        self.pivot = Some(pt(mx, my));
        self.check_mode();
    }

    fn zoom_center(&mut self, f: f32) {
        let (vw, vh) = self.vp_size();
        self.zoom_at(vw / 2., vh / 2., f);
    }

    fn check_mode(&mut self) {
        if self.drag.is_some() || self.tween.is_some() {
            return;
        }
        if self.mode == M::Pill && self.s >= CARD_AT {
            self.switch_mode(M::Card);
        } else if self.mode == M::Card && self.s < PILL_AT {
            self.switch_mode(M::Pill);
        }
    }

    /// Pills open into boxes (and back) in place; the table under the
    /// pointer stays put.
    fn switch_mode(&mut self, m: M) {
        self.mode = m;
        let (vw, vh) = self.vp_size();
        let pv = self.pivot.unwrap_or(pt(vw / 2., vh / 2.));
        let mut anchor = None;
        let mut best = f32::MAX;
        for id in self.shown_ids() {
            let Some(p) = self.cur_pos(id) else { continue };
            let dx = (p.x + W / 2.) * self.s + self.tx - pv.x;
            let dy = (p.y + PH / 2.) * self.s + self.ty - pv.y;
            let d = dx * dx + dy * dy;
            if d < best {
                best = d;
                anchor = Some(id);
            }
        }
        self.morph = Some(Morph {
            from: self.t,
            to: if m == M::Card { 1. } else { 0. },
            start: Instant::now(),
            anchor,
            free: self.cam.is_none(),
        });
    }

    /// Moves the animations on; true while any is still running.
    fn tick(&mut self) -> bool {
        let now = Instant::now();
        let mut busy = false;
        if let Some(c) = &self.cam {
            let k = ease(prog(now, c.start, c.dur));
            let (vw, vh) = self.vp_size();
            let (hw, hh) = (vw / 2., vh / 2.);
            let ca = pt((hw - c.a.tx) / c.a.s, (hh - c.a.ty) / c.a.s);
            let cb = pt((hw - c.b.tx) / c.b.s, (hh - c.b.ty) / c.b.s);
            self.s = lerp(c.a.s.ln(), c.b.s.ln(), k).exp();
            self.tx = hw - lerp(ca.x, cb.x, k) * self.s;
            self.ty = hh - lerp(ca.y, cb.y, k) * self.s;
            if k >= 1. {
                self.cam = None;
            } else {
                busy = true;
            }
            self.check_mode();
        }
        if let Some(mo) = &self.morph {
            let k = ease(prog(now, mo.start, 280.));
            let (anchor, free, from, to) = (mo.anchor, mo.free, mo.from, mo.to);
            let a0 = anchor.and_then(|a| self.cur_pos(a));
            self.t = lerp(from, to, k);
            let a1 = anchor.and_then(|a| self.cur_pos(a));
            if let (Some(a0), Some(a1)) = (a0, a1) {
                if free && self.cam.is_none() {
                    self.tx -= (a1.x - a0.x) * self.s;
                    self.ty -= (a1.y - a0.y) * self.s;
                }
            }
            if k >= 1. {
                self.morph = None;
            } else {
                busy = true;
            }
        }
        if let Some(tw) = &mut self.tween {
            let k = ease(prog(now, tw.start, 380.));
            tw.k = k;
            if k >= 1. {
                self.tween = None;
                self.check_mode();
            } else {
                busy = true;
            }
        }
        let anim = |at: Option<Instant>, ms: f32| at.is_some_and(|a| now.duration_since(a).as_secs_f32() * 1000. < ms);
        busy || anim(self.info_at, 420.) || anim(self.pulse_at, 170.)
    }

    /// Moving to a new picture (focus, tidy up, a switch): tables glide,
    /// then the lines come back.
    fn scene_to(&mut self, next: Scene, focus: Option<(Cam, usize, usize)>) {
        let from: Vec<Option<Pt>> = (0..self.model.nodes.len()).map(|i| self.cur_pos(i)).collect();
        match focus {
            Some((view, depth, center)) => self.focus_st = Some(FocusSt { view, depth, center, scene: next }),
            None => {
                self.focus_st = None;
                self.main = next;
            }
        }
        self.tween = Some(Tween { from, start: Instant::now(), k: 0. });
    }

    // ---- selection and focus --------------------------------------------

    fn select(&mut self, id: Option<usize>) {
        self.sel = id;
        self.hl = id;
    }

    fn go_to(&mut self, id: usize) {
        if self.in_focus() && self.lay().pill.pos[id].is_none() {
            self.exit_focus(true);
        }
        let Some(p) = self.lay().card.pos[id] else { return };
        let ns = self.s.max(0.95);
        let (vw, vh) = self.vp_size();
        let vw = vw - 300.;
        let ch = card_h(&self.model.nodes[id], &self.opts);
        self.anim_to(
            Cam { s: ns, tx: vw / 2. - (p.x + W / 2.) * ns, ty: (vh / 2. - (p.y + ch / 2.) * ns).min(90. - p.y * ns) },
            380.,
        );
        self.select(Some(id));
    }

    fn enter_focus(&mut self, id: usize) {
        let view = self.focus_st.as_ref().map(|f| f.view).unwrap_or(Cam { s: self.s, tx: self.tx, ty: self.ty });
        let depth = self.focus_st.as_ref().map(|f| f.depth).unwrap_or(1);
        let at = self.cur_pos(id).unwrap_or_default();
        let next = build_focus(&self.model, &self.graph, &self.opts, id, depth, at);
        self.scene_to(next, Some((view, depth, id)));
        let ids = self.shown_ids();
        let v = self.fit_for(&ids, 300., false);
        self.anim_to(v, 420.);
        self.select(Some(id));
    }

    fn focused_on(&self) -> Option<usize> {
        self.focus_st.as_ref().map(|f| f.center)
    }

    /// f / the Focus buttons: focus on the selected table; on the table in
    /// focus already, leave focus.
    fn toggle_focus(&mut self) {
        match (self.sel, self.focused_on()) {
            (Some(s), Some(c)) if s == c => self.exit_focus(false),
            (Some(s), _) => self.enter_focus(s),
            (None, Some(_)) => self.exit_focus(false),
            (None, None) => {}
        }
    }

    fn set_depth(&mut self, d: usize) {
        if let Some(f) = &mut self.focus_st {
            f.depth = d.clamp(1, 4);
            let c = f.center;
            self.enter_focus(c);
        }
    }

    fn exit_focus(&mut self, quick: bool) {
        let Some(st) = self.focus_st.take() else { return };
        let main = std::mem::take(&mut self.main);
        self.focus_st = Some(st);
        let view = self.focus_st.as_ref().unwrap().view;
        self.scene_to(main, None);
        if !quick {
            self.anim_to(view, 380.);
        }
    }

    fn relayout(&mut self) {
        self.exit_focus(true);
        let c = self.sel;
        self.select(None);
        self.graph = Rc::new(Graph::build(&self.model, &self.opts));
        let next = build_main(&self.model, &self.graph, &self.opts, &self.moves.borrow());
        self.scene_to(next, None);
        if let Some(c) = c.filter(|&c| self.graph.shown[c]) {
            self.select(Some(c));
        }
    }

    fn tidy(&mut self, cx: &mut Context<Self>) {
        let undo = std::mem::take(&mut *self.moves.borrow_mut());
        let next = build_main(&self.model, &self.graph, &self.opts, &Moves::default());
        self.scene_to(next, None);
        self.say("Laid out again", Some(undo), cx);
    }

    fn undo_tidy(&mut self, m: Moves) {
        *self.moves.borrow_mut() = m;
        let next = build_main(&self.model, &self.graph, &self.opts, &self.moves.borrow());
        self.scene_to(next, None);
    }

    fn say(&mut self, text: &str, undo: Option<Moves>, cx: &mut Context<Self>) {
        self.toast_n += 1;
        let id = self.toast_n;
        let long = undo.is_some();
        self.toast = Some(Toast { text: text.to_owned().into(), undo, id });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(if long { 4200 } else { 1600 })).await;
            let _ = this.update(cx, |this, cx| {
                if this.toast.as_ref().is_some_and(|t| t.id == id) {
                    this.toast = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_info(&mut self, open: Option<bool>) {
        let open = open.unwrap_or(!self.info_open);
        if open == self.info_open {
            return;
        }
        self.info_open = open;
        self.info_at = Some(Instant::now());
        if !open {
            self.pulse_at = Some(Instant::now());
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.ws.update(cx, |w, cx| w.close_diagram(window, cx));
    }

    fn open_details(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let t = self.model.nodes[id].table.clone();
        let _ = self.ws.update(cx, |w, cx| {
            w.close_diagram(window, cx);
            w.open_details(Target::Table(t), window, cx);
        });
    }

    fn pick_sug(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(&id) = self.sug.get(ix) else { return };
        self.find.update(cx, |s, cx| s.set_value("", window, cx));
        self.sug.clear();
        window.focus(&self.focus, cx);
        if !self.graph.shown[id] {
            self.opts.views = true;
            self.relayout();
        }
        self.go_to(id);
        cx.notify();
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.phase, Phase::Ready) && ev.keystroke.key != "escape" {
            return;
        }
        let k = &ev.keystroke;
        let m = &k.modifiers;
        if m.control || m.alt || m.platform {
            return;
        }
        match k.key.as_str() {
            "/" if m.shift => self.toggle_info(None),
            "?" => self.toggle_info(None),
            "/" => {
                window.focus(&self.find.focus_handle(cx), cx);
            }
            "0" => self.fit_all(true),
            "+" | "=" => self.zoom_center(1.25),
            "-" => self.zoom_center(0.8),
            "f" => self.toggle_focus(),
            "escape" => {
                if self.info_open {
                    self.toggle_info(Some(false));
                } else if self.show_open {
                    self.show_open = false;
                } else if self.in_focus() {
                    self.exit_focus(false);
                } else if self.sel.is_some() {
                    self.select(None);
                } else {
                    self.close(window, cx);
                    return;
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ---- pointer --------------------------------------------------------

    fn local(&self, p: Point<Pixels>) -> Pt {
        let o = self.vp.get().origin;
        pt(f32::from(p.x - o.x), f32::from(p.y - o.y))
    }

    fn world(&self, p: Pt) -> Pt {
        pt((p.x - self.tx) / self.s, (p.y - self.ty) / self.s)
    }

    fn node_at(&self, p: Pt) -> Option<usize> {
        let w = self.world(p);
        (0..self.model.nodes.len()).rev().find(|&id| {
            self.cur_pos(id).is_some_and(|q| Rect { x: q.x, y: q.y, w: W, h: self.cur_h(id) }.contains(w))
        })
    }

    fn xl_at(&self, p: Pt) -> Option<usize> {
        if !self.opts.xlines || self.in_focus() || ramp(self.s, XLINES_FROM) < 0.5 {
            return None;
        }
        let sc = |q: Pt| pt(self.tx + q.x * self.s, self.ty + q.y * self.s);
        self.xlines.iter().position(|l| {
            l.pts.windows(2).any(|w| {
                let (a, b) = (sc(w[0]), sc(w[1]));
                let (dx, dy) = (b.x - a.x, b.y - a.y);
                let len2 = (dx * dx + dy * dy).max(1e-6);
                let k = (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0., 1.);
                let (cx, cy) = (a.x + dx * k, a.y + dy * k);
                (p.x - cx).hypot(p.y - cy) < 7.
            })
        })
    }

    fn mouse_down(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.show_open = false;
        if self.info_open {
            self.toggle_info(Some(false));
        }
        let p = self.local(at);
        let nd = self.node_at(p);
        let busy = self.tween.is_some() || self.morph.is_some();
        let m = if self.t >= 0.5 { M::Card } else { M::Pill };
        let node = nd.filter(|_| !busy && self.can_move.get());
        let p0 = node.and_then(|id| self.lay().lay(m).pos[id]).unwrap_or_default();
        self.drag = Some(Drag { at, moved: false, node, click: nd, o: (self.tx, self.ty), m, p0 });
        cx.notify();
    }

    fn mouse_move(&mut self, at: Point<Pixels>, pressed: bool, over: bool, cx: &mut Context<Self>) {
        let Some(d) = &mut self.drag else {
            let p = self.local(at);
            let nd = if over { self.node_at(p) } else { None };
            let in_zone = self.stub_zone.get().is_some_and(|z| z.contains(&at));
            let hl = if in_zone && nd.is_none() { self.hl } else { nd.or(self.sel) };
            let xl = if over && nd.is_none() && !in_zone { self.xl_at(p) } else { None };
            if hl != self.hl || xl != self.xl_on {
                self.hl = hl;
                self.xl_on = xl;
                cx.notify();
            }
            return;
        };
        if !pressed {
            return;
        }
        let (dx, dy) = (f32::from(at.x - d.at.x), f32::from(at.y - d.at.y));
        if !d.moved && dx.hypot(dy) < 4. {
            return;
        }
        d.moved = true;
        let (node, m, p0, o) = (d.node, d.m, d.p0, d.o);
        match node {
            Some(id) => {
                let s = self.s;
                let l = self.lay_mut().lay_mut(m);
                l.pos[id] = Some(pt(p0.x + dx / s, p0.y + dy / s));
                l.moved.insert(id);
                self.hl = Some(id);
            }
            None => {
                self.tx = o.0 + dx;
                self.ty = o.1 + dy;
                self.check_mode();
            }
        }
        cx.notify();
    }

    fn mouse_up(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.drag.take() else { return };
        if !d.moved {
            self.select(d.click);
        } else if let Some(id) = d.node {
            if !self.in_focus() {
                let key = node_key(&self.model.nodes[id]);
                if let Some(p) = self.main.lay(d.m).pos[id] {
                    self.moves.borrow_mut().get_mut(d.m).insert(key, p);
                }
                self.say("Kept where you put it", None, cx);
            }
            self.hl = self.sel;
        }
        self.check_mode();
        cx.notify();
    }

    fn wheel(&mut self, ev: &ScrollEvent, cx: &mut Context<Self>) {
        let dy = match ev.delta {
            ScrollDelta::Lines(l) => l.y * 33.,
            ScrollDelta::Pixels(p) => f32::from(p.y),
        };
        let f = (dy * if ev.modifiers.control { 0.01 } else { 0.0016 }).exp();
        let p = self.local(ev.position);
        self.zoom_at(p.x, p.y, f);
        cx.notify();
    }

    fn mini_go(&mut self, at: Point<Pixels>) {
        let Some(mm) = self.mini_map() else { return };
        let b = self.mini.get();
        let (px_, py_) = (f32::from(at.x - b.origin.x), f32::from(at.y - b.origin.y));
        let wx = (px_ - mm.ox) / mm.k + mm.b.x;
        let wy = (py_ - mm.oy) / mm.k + mm.b.y;
        let (vw, vh) = self.vp_size();
        self.tx = vw / 2. - wx * self.s;
        self.ty = vh / 2. - wy * self.s;
    }

    fn mini_map(&self) -> Option<MiniMap> {
        let ids = self.shown_ids();
        if ids.is_empty() {
            return None;
        }
        let (mut x1, mut y1, mut x2, mut y2) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for &id in &ids {
            let Some(p) = self.cur_pos(id) else { continue };
            x1 = x1.min(p.x);
            y1 = y1.min(p.y);
            x2 = x2.max(p.x + W);
            y2 = y2.max(p.y + self.cur_h(id));
        }
        let pad = 60.;
        let b = Rect { x: x1 - pad, y: y1 - pad, w: x2 - x1 + 2. * pad, h: y2 - y1 + 2. * pad };
        let (wm, hm) = (MINI_W, MINI_H);
        let k = (wm / b.w).min(hm / b.h);
        Some(MiniMap { b, k, ox: (wm - b.w * k) / 2., oy: (hm - b.h * k) / 2. })
    }
}

const MINI_W: f32 = 210.;
const MINI_H: f32 = 140.;

#[derive(Clone, Copy)]
struct MiniMap {
    b: Rect,
    k: f32,
    ox: f32,
    oy: f32,
}

// ---- the picture ------------------------------------------------------

#[derive(Clone, Copy)]
enum Cmd {
    M(Pt),
    L(Pt),
    Q(Pt, Pt),
}

#[derive(Clone, Copy, PartialEq)]
enum Stroke {
    Edge,
    Cross,
    On,
    Xl,
    XlOn,
}

struct PathPaint {
    cmds: Vec<Cmd>,
    stroke: Stroke,
    dashed: bool,
    alpha: f32,
}

struct NodePaint {
    id: usize,
    r: Rect,
    alpha: f32,
    on: bool,
    sel: bool,
    xc: usize,
}

struct FramePaint {
    r: Rect,
    hue: u32,
    name: String,
    tables: usize,
}

/// Everything the canvas draws this frame, in world units.
struct Pic {
    s: f32,
    tx: f32,
    ty: f32,
    t: f32,
    notext: bool,
    model: Rc<Model>,
    opts: Opts,
    frames: Vec<FramePaint>,
    paths: Vec<PathPaint>,
    nodes: Vec<NodePaint>,
    label: Option<(Rect, String, u32)>,
    xl_label: Option<(Pt, String, String, String)>,
    mono: SharedString,
}

fn foot(c: &mut Vec<Cmd>, x: f32, y: f32, o: f32) {
    c.extend([Cmd::M(pt(x + o * 10., y)), Cmd::L(pt(x, y - 5.)), Cmd::M(pt(x + o * 10., y)), Cmd::L(pt(x, y + 5.))]);
}

fn bar(c: &mut Vec<Cmd>, x: f32, y: f32, o: f32) {
    c.extend([Cmd::M(pt(x + o * 7., y - 5.)), Cmd::L(pt(x + o * 7., y + 5.))]);
}

/// One turn at x = X between (x0, y0) and (x1, y1), rounded corners.
fn elbow(x0: f32, y0: f32, xx: f32, y1: f32, x1: f32) -> Vec<Cmd> {
    let dy = y1 - y0;
    if dy.abs() < 0.5 {
        return vec![Cmd::M(pt(x0, y0)), Cmd::L(pt(x1, y1))];
    }
    let g = dy.signum();
    let s0 = if xx - x0 == 0. { 1. } else { (xx - x0).signum() };
    let s1 = if x1 - xx == 0. { 1. } else { (x1 - xx).signum() };
    let r = 8f32.min(dy.abs() / 2.).min((xx - x0).abs()).min((x1 - xx).abs()).max(0.);
    vec![
        Cmd::M(pt(x0, y0)),
        Cmd::L(pt(xx - s0 * r, y0)),
        Cmd::Q(pt(xx, y0), pt(xx, y0 + g * r)),
        Cmd::L(pt(xx, y1 - g * r)),
        Cmd::Q(pt(xx, y1), pt(xx + s1 * r, y1)),
        Cmd::L(pt(x1, y1)),
    ]
}

fn ortho(hs: &[Hop]) -> Vec<Cmd> {
    let mut d = Vec::new();
    for (i, h) in hs.iter().enumerate() {
        d.push(if i == 0 { Cmd::M(pt(h.x0, h.y0)) } else { Cmd::L(pt(h.x0, h.y0)) });
        let dy = h.y1 - h.y0;
        if dy.abs() < 0.5 {
            d.push(Cmd::L(pt(h.x1, h.y1)));
            continue;
        }
        let g = if dy > 0. { 1. } else { -1. };
        let r = 9f32.min(dy.abs() / 2.).min(h.lx - h.x0 - 1.).min(h.x1 - h.lx - 1.).max(0.);
        d.extend([
            Cmd::L(pt(h.lx - r, h.y0)),
            Cmd::Q(pt(h.lx, h.y0), pt(h.lx, h.y0 + g * r)),
            Cmd::L(pt(h.lx, h.y1 - g * r)),
            Cmd::Q(pt(h.lx, h.y1), pt(h.lx + r, h.y1)),
            Cmd::L(pt(h.x1, h.y1)),
        ]);
    }
    d
}

fn round_path(p: &[Pt], rr: f32) -> Vec<Cmd> {
    let mut d = vec![Cmd::M(p[0])];
    for i in 1..p.len() - 1 {
        let (a, b, c) = (p[i - 1], p[i], p[i + 1]);
        let l1 = (b.x - a.x).hypot(b.y - a.y);
        let l2 = (c.x - b.x).hypot(c.y - b.y);
        let r = rr.min(l1 / 2.).min(l2 / 2.);
        if r < 0.5 {
            d.push(Cmd::L(b));
            continue;
        }
        d.push(Cmd::L(pt(b.x + (a.x - b.x) / l1 * r, b.y + (a.y - b.y) / l1 * r)));
        d.push(Cmd::Q(b, pt(b.x + (c.x - b.x) / l2 * r, b.y + (c.y - b.y) / l2 * r)));
    }
    d.push(Cmd::L(p[p.len() - 1]));
    d
}

impl DiagramView {
    fn port(&self, id: usize, col: Option<&str>, right: bool) -> Pt {
        let p = self.cur_pos(id).unwrap_or_default();
        let n = &self.model.nodes[id];
        pt(if right { p.x + W } else { p.x }, p.y + lerp(PH / 2., row_off(n, &self.opts, M::Card, col), self.t))
    }

    fn edge_cmds(&self, i: usize) -> Option<Vec<Cmd>> {
        let e = &self.graph.edges[i];
        let (a, b) = (self.cur_pos(e.p)?, self.cur_pos(e.c)?);
        if e.k == EK::S {
            let mut r = self.port(e.c, e.pcol.as_deref(), true);
            let mut q = self.port(e.c, e.ccol.as_deref(), true);
            if (q.y - r.y).abs() < 10. {
                r.y -= 6.;
                q.y += 6.;
            }
            let mut d = elbow(r.x, r.y, r.x + 22., q.y, q.x);
            bar(&mut d, r.x, r.y, 1.);
            foot(&mut d, q.x, q.y, 1.);
            return Some(d);
        }
        if e.k.cross() && !self.in_focus() {
            return None;
        }
        let mm = if self.t < 0.5 { M::Pill } else { M::Card };
        let lay = self.lay();
        let mv = lay.lay(mm).moved.contains(&e.p) || lay.lay(mm).moved.contains(&e.c);
        let (hp, hc) = (lay.pill.hops.get(&i), lay.card.hops.get(&i));
        if let (Some(hp), Some(hc), false) = (hp, hc, mv) {
            if hp.len() == hc.len() {
                let t = self.t;
                let hs: Vec<Hop> = hp
                    .iter()
                    .zip(hc)
                    .map(|(h, c)| Hop {
                        x0: lerp(h.x0, c.x0, t),
                        y0: lerp(h.y0, c.y0, t),
                        lx: lerp(h.lx, c.lx, t),
                        x1: lerp(h.x1, c.x1, t),
                        y1: lerp(h.y1, c.y1, t),
                    })
                    .collect();
                let mut d = ortho(&hs);
                if e.k.is_key() {
                    let (f, l) = (hs[0], hs[hs.len() - 1]);
                    bar(&mut d, f.x0, f.y0, 1.);
                    foot(&mut d, l.x1, l.y1, -1.);
                }
                return Some(d);
            }
        }
        let (pa, pb, da, db) = if a.x + W + 24. <= b.x {
            (self.port(e.p, e.pcol.as_deref(), true), self.port(e.c, e.ccol.as_deref(), false), 1., -1.)
        } else if b.x + W + 24. <= a.x {
            (self.port(e.p, e.pcol.as_deref(), false), self.port(e.c, e.ccol.as_deref(), true), -1., 1.)
        } else {
            (self.port(e.p, e.pcol.as_deref(), true), self.port(e.c, e.ccol.as_deref(), true), 1., 1.)
        };
        let xx = if da == db { pa.x.max(pb.x) + 28. } else { (pa.x + pb.x) / 2. };
        let mut d = elbow(pa.x, pa.y, xx, pb.y, pb.x);
        if e.k.is_key() {
            bar(&mut d, pa.x, pa.y, da);
            foot(&mut d, pb.x, pb.y, db);
        }
        Some(d)
    }

    fn frame_rects(&self) -> Vec<Option<(Rect, usize)>> {
        let mut out = vec![None; self.model.schemas.len()];
        if self.in_focus() {
            return out;
        }
        let mut acc: Vec<Option<(f32, f32, f32, f32, usize)>> = vec![None; self.model.schemas.len()];
        for id in 0..self.model.nodes.len() {
            let Some(p) = self.cur_pos(id) else { continue };
            let n = &self.model.nodes[id];
            let h = if self.t >= 0.5 { card_h(n, &self.opts) } else { self.cur_h(id) };
            let a = acc[n.schema].get_or_insert((f32::MAX, f32::MAX, f32::MIN, f32::MIN, 0));
            a.0 = a.0.min(p.x);
            a.1 = a.1.min(p.y);
            a.2 = a.2.max(p.x + W);
            a.3 = a.3.max(p.y + h);
            if !n.view {
                a.4 += 1;
            }
        }
        let pad = lerp(30., 44., self.t);
        for (i, a) in acc.into_iter().enumerate() {
            if let Some((x1, y1, x2, y2, n)) = a {
                out[i] = Some((Rect { x: x1 - pad, y: y1 - pad, w: x2 - x1 + 2. * pad, h: y2 - y1 + 2. * pad }, n));
            }
        }
        out
    }

    fn xl_text(&self, l: &XLine) -> String {
        let g = &self.graph.xl[l.group];
        let mut s = String::new();
        if l.keys > 0 {
            s += &format!("{} {}", l.keys, if l.keys > 1 { "keys" } else { "key" });
        }
        if l.keys > 0 && l.views > 0 {
            s += ", ";
        }
        if l.views > 0 {
            s += &format!("{} {}", l.views, if l.views > 1 { "views" } else { "view" });
        }
        let _ = g;
        s
    }

    /// The list of a table's links to other schemas: rows and where it goes.
    fn stub_card(&self, window: &Window) -> Option<StubCard> {
        self.stub_zone.set(None);
        let id = self.hl?;
        // The link list is a detail too: not on the far-out overview.
        if self.in_focus() || self.tween.is_some() || self.s < HOVER_AT {
            return None;
        }
        let p = self.cur_pos(id)?;
        let (mut outs, mut ins) = (Vec::new(), Vec::new());
        for &i in &self.graph.edge_of[id] {
            let e = &self.graph.edges[i];
            if !e.k.cross() {
                continue;
            }
            if e.c == id {
                outs.push((e.p, e.k.is_key()));
            } else {
                ins.push((e.c, e.k.is_key()));
            }
        }
        if outs.is_empty() && ins.is_empty() {
            return None;
        }
        // Size on screen, then where it fits in the world.
        let ts_ = window.text_system();
        let ui = font(crate::fonts::UI);
        let wid = |s: &str, size: f32| -> f32 {
            let run = TextRun { len: s.len(), font: ui.clone(), color: black(), background_color: None, underline: None, strikethrough: None };
            f32::from(ts_.shape_line(s.to_owned().into(), px(size), &[run], None).width)
        };
        let mut w = 230f32;
        for &(o, key) in outs.iter().chain(&ins) {
            let n = &self.model.nodes[o];
            let row = 4. + 8. + 7. + 8. + wid(&n.name, 13.) + if key { 0. } else { 8. + wid("view", 12.5) + 10. } + 8.
                + wid(&self.model.schemas[n.schema].name, 12.5) + 8. + 13. + 8. + 4.;
            w = w.max(row);
        }
        let mut h = 8.;
        if !outs.is_empty() {
            h += 26. + 1. + 28. * outs.len() as f32;
        }
        if !ins.is_empty() {
            h += if outs.is_empty() { 26. } else { 34. } + 1. + 28. * ins.len() as f32;
        }
        let k = 1. / self.s;
        let node = Rect { x: p.x, y: p.y, w: W, h: self.cur_h(id) };
        let mut others: Vec<Rect> = self
            .shown_ids()
            .into_iter()
            .filter(|&o| o != id)
            .filter_map(|o| self.cur_pos(o).map(|q| Rect { x: q.x, y: q.y, w: W, h: self.cur_h(o) }))
            .collect();
        // Keep clear of the side card and the overview too (screen boxes,
        // weighed heavily so a table is a better place to cover).
        let (vw, vh) = self.vp_size();
        let mut screen = vec![Rect { x: vw - 12. - MINI_W, y: vh - 12. - MINI_H, w: MINI_W, h: MINI_H }];
        if self.sel.is_some() {
            screen.push(Rect { x: vw - 56. - 280., y: 12., w: 280., h: (vh - 180.).min(520.) });
        }
        for r in screen {
            let wr = Rect { x: (r.x - self.tx) / self.s, y: (r.y - self.ty) / self.s, w: r.w / self.s, h: r.h / self.s };
            for _ in 0..4 {
                others.push(wr);
            }
        }
        let (at, a, b) = place_card(node, w * k, h * k, k, &others);
        let at = pt(self.tx + at.x * self.s, self.ty + at.y * self.s);
        let o = self.vp.get().origin;
        let (nx, ny) = (self.tx + node.x * self.s, self.ty + node.y * self.s);
        let (nw, nh) = (node.w * self.s, node.h * self.s);
        let (x1, y1) = (nx.min(at.x), ny.min(at.y));
        let (x2, y2) = ((nx + nw).max(at.x + w), (ny + nh).max(at.y + h));
        self.stub_zone.set(Some(Bounds { origin: point(o.x + px(x1), o.y + px(y1)), size: size(px(x2 - x1), px(y2 - y1)) }));
        Some(StubCard { at, w, outs, ins, line: (a, b) })
    }

    fn picture(&self, stub: Option<&StubCard>) -> Pic {
        let model = self.model.clone();
        let hl = self.hl;
        let notext = self.s < TEXT_AT && self.t < 0.5;
        let mut nb: HashSet<usize> = HashSet::new();
        let mut on_edges: HashSet<usize> = HashSet::new();
        if let Some(h) = hl {
            for &i in &self.graph.edge_of[h] {
                on_edges.insert(i);
                let e = &self.graph.edges[i];
                nb.insert(if e.p == h { e.c } else { e.p });
            }
        }
        let frames: Vec<FramePaint> = self
            .frame_rects()
            .into_iter()
            .enumerate()
            .filter_map(|(i, f)| {
                f.map(|(r, n)| FramePaint { r, hue: model.schemas[i].hue, name: model.schemas[i].name.clone(), tables: n })
            })
            .collect();
        let mut paths = Vec::new();
        // In focus there are only a few tables: every line shows.
        let lod_e = if self.in_focus() { 1. } else { ramp(self.s, EDGES_FROM) };
        let lod_x = ramp(self.s, XLINES_FROM);
        if self.tween.is_none() {
            for i in 0..self.graph.edges.len() {
                let on = on_edges.contains(&i);
                // Far out only the pointed-at table keeps its lines.
                if !on && lod_e <= 0.01 {
                    continue;
                }
                let Some(cmds) = self.edge_cmds(i) else { continue };
                let e = &self.graph.edges[i];
                let alpha = lod_e.max(on as u8 as f32) * if on {
                    1.
                } else if hl.is_some() {
                    0.3
                } else if notext {
                    0.55
                } else {
                    1.
                };
                let stroke = if on {
                    Stroke::On
                } else if e.k.cross() {
                    Stroke::Cross
                } else {
                    Stroke::Edge
                };
                paths.push(PathPaint { cmds, stroke, dashed: e.k.view(), alpha });
            }
        }
        // Lines between schemas.
        let mut xl_label = None;
        if self.opts.xlines && !self.in_focus() && self.tween.is_none() && lod_x > 0.01 {
            let f = 1. / self.s.max(0.3);
            let rr = (12. / self.s).min(60.);
            for (j, l) in self.xlines.iter().enumerate() {
                let mut cmds = round_path(&l.pts, rr);
                if l.keys > 0 {
                    let ((xa, ya), oa) = ((l.end_a.0.x, l.end_a.0.y), l.end_a.1);
                    let ((xb, yb), ob) = ((l.end_b.0.x, l.end_b.0.y), l.end_b.1);
                    cmds.extend([
                        Cmd::M(pt(xa, ya + oa * 10. * f)),
                        Cmd::L(pt(xa - 5. * f, ya)),
                        Cmd::M(pt(xa, ya + oa * 10. * f)),
                        Cmd::L(pt(xa + 5. * f, ya)),
                        Cmd::M(pt(xb - 5. * f, yb + ob * 7. * f)),
                        Cmd::L(pt(xb + 5. * f, yb + ob * 7. * f)),
                    ]);
                }
                let on = self.xl_on == Some(j);
                paths.push(PathPaint {
                    cmds,
                    stroke: if on { Stroke::XlOn } else { Stroke::Xl },
                    dashed: l.keys == 0,
                    alpha: lod_x * if hl.is_some() && !on { 0.4 } else { 1. },
                });
                if on {
                    let g = &self.graph.xl[l.group];
                    xl_label = Some((
                        l.label,
                        model.schemas[g.a].name.clone(),
                        model.schemas[g.b].name.clone(),
                        self.xl_text(l),
                    ));
                }
            }
        }
        if let Some(sc) = stub {
            paths.push(PathPaint {
                cmds: vec![Cmd::M(sc.line.0), Cmd::L(sc.line.1)],
                stroke: Stroke::On,
                dashed: false,
                alpha: 1.,
            });
        }
        let mut nodes = Vec::new();
        for id in 0..model.nodes.len() {
            let Some(p) = self.cur_pos(id) else { continue };
            let on = hl == Some(id);
            let alpha = if hl.is_some() && !on && !nb.contains(&id) { 0.6 } else { 1. };
            nodes.push(NodePaint {
                id,
                r: Rect { x: p.x, y: p.y, w: W, h: self.cur_h(id) },
                alpha,
                on,
                sel: self.sel == Some(id),
                xc: self.graph.cross_count(id),
            });
        }
        let label = match hl {
            Some(h) if self.t < 0.5 && self.s >= HOVER_AT && self.s < TEXT_AT && self.tween.is_none() => self.cur_pos(h).map(|p| {
                let n = &model.nodes[h];
                (Rect { x: p.x, y: p.y, w: W, h: PH }, n.name.clone(), model.schemas[n.schema].hue)
            }),
            _ => None,
        };
        Pic {
            s: self.s,
            tx: self.tx,
            ty: self.ty,
            t: self.t,
            notext,
            model,
            opts: self.opts,
            frames,
            paths,
            nodes,
            label,
            xl_label,
            mono: crate::fonts::mono(),
        }
    }
}

struct StubCard {
    at: Pt,
    w: f32,
    outs: Vec<(usize, bool)>,
    ins: Vec<(usize, bool)>,
    line: (Pt, Pt),
}

// ---- painting ---------------------------------------------------------

struct Painter<'a> {
    o: Point<Pixels>,
    s: f32,
    tx: f32,
    ty: f32,
    window: &'a mut Window,
    cx: &'a mut App,
}

impl Painter<'_> {
    fn sp(&self, p: Pt) -> Point<Pixels> {
        point(self.o.x + px(self.tx + p.x * self.s), self.o.y + px(self.ty + p.y * self.s))
    }

    fn sr(&self, r: Rect) -> Bounds<Pixels> {
        Bounds { origin: self.sp(pt(r.x, r.y)), size: size(px(r.w * self.s), px(r.h * self.s)) }
    }

    fn quad(&mut self, b: Bounds<Pixels>, radius: f32, bg: Hsla, border: Hsla, bw: f32, dashed: bool) {
        self.window.paint_quad(quad(
            b,
            px(radius),
            bg,
            px(bw),
            border,
            if dashed { BorderStyle::Dashed } else { BorderStyle::Solid },
        ));
    }

    fn path(&mut self, cmds: &[Cmd], width: f32, color: Hsla, dashed: bool) {
        let mut pb = PathBuilder::stroke(px(width));
        if dashed {
            pb = pb.dash_array(&[px(5.), px(4.)]);
        }
        for c in cmds {
            match *c {
                Cmd::M(p) => pb.move_to(self.sp(p)),
                Cmd::L(p) => pb.line_to(self.sp(p)),
                Cmd::Q(c, p) => pb.curve_to(self.sp(p), self.sp(c)),
            }
        }
        if let Ok(path) = pb.build() {
            self.window.paint_path(path, color);
        }
    }

    fn measure(&self, s: &str, f: &Font, size: f32) -> f32 {
        let run = TextRun { len: s.len(), font: f.clone(), color: black(), background_color: None, underline: None, strikethrough: None };
        f32::from(self.window.text_system().shape_line(s.to_owned().into(), px(size), &[run], None).width)
    }

    /// One line of text, cut with … to `max` wide; returns its width.
    #[allow(clippy::too_many_arguments)]
    fn text(&mut self, s: &str, f: &Font, size: f32, color: Hsla, x: Pixels, cy: Pixels, max: Option<f32>, right: bool) -> f32 {
        if s.is_empty() || size < 3. {
            return 0.;
        }
        let run = |len| TextRun { len, font: f.clone(), color, background_color: None, underline: None, strikethrough: None };
        let ts_ = self.window.text_system().clone();
        let mut line = ts_.shape_line(s.to_owned().into(), px(size), &[run(s.len())], None);
        if let Some(max) = max {
            if f32::from(line.width) > max {
                let ell = ts_.shape_line("…".into(), px(size), &[run("…".len())], None);
                let cut = line.index_for_x(px((max - f32::from(ell.width)).max(0.))).unwrap_or(0);
                let mut cut = cut.min(s.len());
                while !s.is_char_boundary(cut) {
                    cut -= 1;
                }
                let t = format!("{}…", &s[..cut]);
                line = ts_.shape_line(t.clone().into(), px(size), &[run(t.len())], None);
            }
        }
        let w = f32::from(line.width);
        let lh = px(size * 1.3);
        let x = if right { x - line.width } else { x };
        let _ = line.paint(point(x, cy - lh / 2.), lh, TextAlign::Left, None, self.window, self.cx);
        w
    }

    fn icon(&mut self, name: &str, cx_: Pixels, cy: Pixels, sz: f32, color: Hsla) {
        let b = Bounds { origin: point(cx_ - px(sz / 2.), cy - px(sz / 2.)), size: size(px(sz), px(sz)) };
        let _ = self.window.paint_svg(b, format!("icons/{name}.svg").into(), None, TransformationMatrix::unit(), color, self.cx);
    }
}

fn paint_pic(pic: &Pic, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let bg = colors::bg_panel();
    window.paint_quad(fill(bounds, bg));
    // Dots, fixed to the screen.
    let dot: Hsla = mix(bg, colors::border(), if colors::is_light() { 0.9 } else { 0.7 }).into();
    let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let mut y = 11.;
    while y < h {
        let mut x = 11.;
        while x < w {
            window.paint_quad(quad(
                Bounds { origin: point(bounds.origin.x + px(x - 1.), bounds.origin.y + px(y - 1.)), size: size(px(2.), px(2.)) },
                px(1.),
                dot,
                px(0.),
                transparent_black(),
                BorderStyle::Solid,
            ));
            x += 22.;
        }
        y += 22.;
    }
    let ui = font(crate::fonts::UI);
    let semi = Font { weight: FontWeight::SEMIBOLD, ..ui.clone() };
    let mut ui_n = ui.clone();
    ui_n.weight = FontWeight(crate::fonts::UI_WEIGHT);
    let mono = font(pic.mono.clone());
    let mono_semi = Font { weight: FontWeight::SEMIBOLD, ..mono.clone() };
    let s = pic.s;
    let view = Rect { x: -pic.tx / s, y: -pic.ty / s, w: w / s, h: h / s };
    let seen = |r: &Rect| r.x < view.x + view.w && r.x + r.w > view.x && r.y < view.y + view.h && r.y + r.h > view.y;
    let mut p = Painter { o: bounds.origin, s, tx: pic.tx, ty: pic.ty, window, cx };
    // Frames first, then the lines, then each schema's name above its frame
    // on a small backing, so lines passing by never hide it.
    for f in &pic.frames {
        let b = p.sr(f.r);
        // The frame takes its schema's colour, faded and see-through, so
        // each block reads as one schema's ground.
        p.quad(b, 18. * s, with_a(frame_fill(f.hue), 0.72), with_a(tint(f.hue, 0.3), 0.8), 1., false);
    }
    // Lines under the tables.
    for pp in &pic.paths {
        let (width, color) = match pp.stroke {
            Stroke::Edge => (1.4, with_a(edge_ink(), pp.alpha)),
            Stroke::Cross => (1.4, with_a(mix(edge_ink(), colors::bg_base(), 0.2), pp.alpha)),
            Stroke::On => (2., with_a(colors::focus(), 1.)),
            Stroke::Xl => (1.6, with_a(mix(edge_ink(), colors::bg_base(), 0.1), pp.alpha)),
            Stroke::XlOn => (2.2, with_a(colors::focus(), 1.)),
        };
        p.path(&pp.cmds, width, color, pp.dashed);
    }
    for f in &pic.frames {
        let b = p.sr(f.r);
        let fs = 14f32.min(f.r.w * s / 9.);
        if fs < 11. {
            continue;
        }
        let cy = b.origin.y - px(6. + fs * 0.65);
        let dot = fs * 0.55;
        let x0 = b.origin.x;
        let max = f.r.w * s - dot - 8.;
        let count = format!("{} tables", f.tables);
        let nw = p.measure(&f.name, &semi, fs).min(max);
        let cw = if f.r.w * s >= 200. { p.measure(&count, &ui_n, fs * 0.9).min(max - nw) } else { 0. };
        let w = dot + fs * 0.5 + nw + if cw > 0. { fs * 0.5 + cw } else { 0. };
        let back = Bounds { origin: point(x0 - px(5.), cy - px(fs * 0.75)), size: size(px(w + 10.), px(fs * 1.5)) };
        p.quad(back, 5., colors::bg_panel().into(), transparent_black(), 0., false);
        p.window.paint_quad(quad(
            Bounds { origin: point(x0, cy - px(dot / 2.)), size: size(px(dot), px(dot)) },
            px(dot / 2.),
            Hsla::from(rgb(f.hue)),
            px(0.),
            transparent_black(),
            BorderStyle::Solid,
        ));
        p.text(&f.name, &semi, fs, colors::text_soft().into(), x0 + px(dot + fs * 0.5), cy, Some(max), false);
        if cw > 0. {
            let x = x0 + px(dot + fs * 0.5 + nw + fs * 0.5);
            p.text(&count, &ui_n, fs * 0.9, colors::text_muted().into(), x, cy, Some(max - nw), false);
        }
    }
    // Tables.
    let card = pic.t >= 0.5;
    for np in &pic.nodes {
        if !seen(&np.r) {
            continue;
        }
        let n = &pic.model.nodes[np.id];
        let hue = pic.model.schemas[n.schema].hue;
        let a = np.alpha;
        let b = p.sr(np.r);
        let radius = lerp(PH / 2., 7., pic.t) * s;
        if !card {
            p.quad(b, radius, with_a(tint(hue, 0.2), a), with_a(tint(hue, 0.45), a), 1., n.view);
            if !pic.notext {
                let fs = 12.5f32.min(27. * s);
                let pad = 16. * s;
                let cy = b.origin.y + b.size.height / 2.;
                let mut right = b.origin.x + b.size.width - px(pad);
                if np.xc > 0 {
                    let w = p.text(&format!("↗ {}", np.xc), &ui_n, fs * 0.85, with_a(colors::text_muted(), a), right, cy, None, true);
                    right -= px(w + fs * 0.5);
                }
                let max = f32::from(right - b.origin.x) - pad;
                p.text(&n.name, &semi, fs, with_a(colors::text(), a), b.origin.x + px(pad), cy, Some(max), false);
            }
            continue;
        }
        // A box with its columns.
        if np.on || np.sel {
            let ring = if np.sel { 3. } else { 2. };
            let rc = if np.sel { with_a(colors::focus(), 0.35) } else { focus_soft().into() };
            let rb = Bounds {
                origin: point(b.origin.x - px(ring), b.origin.y - px(ring)),
                size: size(b.size.width + px(2. * ring), b.size.height + px(2. * ring)),
            };
            p.quad(rb, radius + ring, rc, transparent_black(), 0., false);
        } else {
            let sh = Bounds { origin: point(b.origin.x, b.origin.y + px(1.)), size: b.size };
            p.quad(sh, radius, with_a(rgb(0x000000), 0.06 * a), transparent_black(), 0., false);
        }
        let border = if np.on || np.sel { with_a(colors::focus(), a) } else if n.view { with_a(colors::text_muted(), a * 0.8) } else { with_a(box_border(), a) };
        p.quad(b, radius, with_a(colors::bg_base(), a), border, 1., n.view);
        let mask = ContentMask { bounds: b };
        let pic_ref = pic;
        let (ui_c, semi_c, mono_c, mono_s) = (ui_n.clone(), semi.clone(), mono.clone(), mono_semi.clone());
        let Painter { o, s: ps, tx, ty, window, cx } = p;
        window.with_content_mask(Some(mask), |window| {
            let mut p = Painter { o, s: ps, tx, ty, window, cx };
            paint_box(&mut p, pic_ref, np, b, hue, a, &ui_c, &semi_c, &mono_c, &mono_s);
        });
        p = Painter { o, s: ps, tx, ty, window, cx };
    }
    // The pill under the pointer, grown to show its name.
    if let Some((r, name, hue)) = &pic.label {
        let b = p.sr(*r);
        let cx_ = b.origin.x + b.size.width / 2.;
        let cy = b.origin.y + b.size.height / 2.;
        let ts_ = p.window.text_system().clone();
        let run = TextRun { len: name.len(), font: semi.clone(), color: colors::text().into(), background_color: None, underline: None, strikethrough: None };
        let nw = f32::from(ts_.shape_line(name.clone().into(), px(12.5), &[run], None).width);
        let w = f32::from(b.size.width).max(nw + 26.);
        let lb = Bounds { origin: point(cx_ - px(w / 2.), cy - px(12.)), size: size(px(w), px(24.)) };
        p.quad(lb, 12., tint(*hue, 0.2).into(), colors::focus().into(), 1., false);
        p.text(name, &semi, 12.5, colors::text().into(), cx_ - px(nw / 2.), cy, None, false);
    }
    // Naming the line between schemas under the pointer.
    if let Some((at, a, b_, what)) = &pic.xl_label {
        let c = p.sp(*at);
        let ts_ = p.window.text_system().clone();
        let mw = |t: &str, f: &Font| {
            let run = TextRun { len: t.len(), font: f.clone(), color: black(), background_color: None, underline: None, strikethrough: None };
            f32::from(ts_.shape_line(t.to_owned().into(), px(12.5), &[run], None).width)
        };
        let first = format!("{a} → ");
        let last = format!(" · {what}");
        let (w1, w2, w3) = (mw(&first, &ui_n), mw(b_, &semi), mw(&last, &ui_n));
        let w = w1 + w2 + w3 + 16.;
        let lb = Bounds { origin: point(c.x - px(w / 2.), c.y - px(11.)), size: size(px(w), px(22.)) };
        p.quad(lb, 11., colors::bg_elevated().into(), colors::focus().into(), 1., false);
        let x = lb.origin.x + px(8.);
        p.text(&first, &ui_n, 12.5, colors::text_soft().into(), x, c.y, None, false);
        p.text(b_, &semi, 12.5, colors::text().into(), x + px(w1), c.y, None, false);
        p.text(&last, &ui_n, 12.5, colors::text_soft().into(), x + px(w1 + w2), c.y, None, false);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_box(p: &mut Painter, pic: &Pic, np: &NodePaint, b: Bounds<Pixels>, hue: u32, a: f32, ui: &Font, semi: &Font, mono: &Font, mono_s: &Font) {
    let n = &pic.model.nodes[np.id];
    let s = pic.s;
    let x0 = b.origin.x;
    let y0 = b.origin.y;
    let wpx = b.size.width;
    let u = |v: f32| px(v * s);
    // Header: the schema's colour on top, a line under it.
    p.window.paint_quad(fill(Bounds { origin: point(x0, y0), size: size(wpx, u(3.)) }, with_a(rgb(hue), a)));
    p.window.paint_quad(fill(Bounds { origin: point(x0, y0 + u(HEAD - 1.)), size: size(wpx, px(1.)) }, with_a(line2(), a)));
    let hy = y0 + u(HEAD / 2. + 1.5);
    let ink = with_a(colors::text(), a);
    let muted = with_a(colors::text_muted(), a);
    p.icon(if n.view { "eye" } else { "table-2" }, x0 + u(17.), hy, 14. * s, with_a(colors::text_soft(), a));
    let mut right = x0 + wpx - u(10.);
    if np.xc > 0 {
        let w = p.text(&format!("↗ {}", np.xc), ui, 12.5 * s, muted, right, hy, None, true);
        right -= px(w) + u(7.);
    }
    if n.view {
        let w = p.text("view", ui, 12.5 * s, muted, right, hy, None, true);
        right -= px(w) + u(7.);
    }
    let nx = x0 + u(31.);
    p.text(&n.name, semi, 13. * s, ink, nx, hy, Some(f32::from(right - nx)), false);
    // Columns.
    let cols = vis_cols(n, &pic.opts);
    for (i, c) in cols.iter().enumerate() {
        let cy = y0 + u(HEAD + i as f32 * ROW + ROW / 2.);
        let mx = x0 + u(15.);
        if c.pk {
            p.icon("key-round", mx, cy, 12. * s, with_a(colors::warn(), a));
        } else if c.fk.is_some() {
            p.icon("link", mx, cy, 12. * s, with_a(colors::focus(), a));
        } else if c.ix {
            let r = 3.5 * s;
            p.window.paint_quad(quad(
                Bounds { origin: point(mx - px(r), cy - px(r)), size: size(px(2. * r), px(2. * r)) },
                px(r),
                transparent_black(),
                px(1.5 * s),
                muted,
                BorderStyle::Solid,
            ));
        }
        let tw = p.text(&c.ty, mono, 12.5 * s, muted, x0 + wpx - u(10.), cy, Some(110. * s), true);
        let nx = x0 + u(28.);
        let max = f32::from(x0 + wpx - u(10.) - nx) - tw - 6. * s;
        p.text(&c.name, if c.pk { mono_s } else { mono }, 12.5 * s, ink, nx, cy, Some(max), false);
    }
    // Indexes at the end of the box.
    if pic.opts.indexes && !n.indexes.is_empty() {
        let top = y0 + u(HEAD + cols.len() as f32 * ROW + 4.);
        p.window.paint_quad(fill(Bounds { origin: point(x0, top), size: size(wpx, px(1.)) }, with_a(line2(), a)));
        let hy = top + u(2. + 11.);
        p.icon("arrow-down-wide-narrow", x0 + u(16.), hy, 12. * s, muted);
        p.text(&format!("Indexes {}", n.indexes.len()), ui, 12.5 * s, muted, x0 + u(28.), hy, None, false);
        for (i, x) in n.indexes.iter().enumerate() {
            let cy = top + u(24. + i as f32 * ROW + ROW / 2.);
            let mx = x0 + u(15.);
            match x.kind {
                IxKind::Primary => p.icon("key-round", mx, cy, 12. * s, with_a(colors::warn(), a)),
                IxKind::Unique => {
                    let bw = 12. * s;
                    let bh = 14. * s;
                    p.quad(
                        Bounds { origin: point(mx - px(bw / 2.), cy - px(bh / 2.)), size: size(px(bw), px(bh)) },
                        3. * s,
                        transparent_black(),
                        with_a(colors::border(), a),
                        1.,
                        false,
                    );
                    let w = 7. * s;
                    p.text("U", semi, 10.5 * s, with_a(colors::text_soft(), a), mx - px(w / 2.), cy, None, false);
                }
                IxKind::Index => {}
            }
            let kind = match x.kind {
                IxKind::Primary => "primary",
                IxKind::Unique => "unique",
                IxKind::Index => "",
            };
            let kw = p.text(kind, ui, 12.5 * s, muted, x0 + wpx - u(10.), cy, None, true);
            let nx = x0 + u(28.);
            let max = f32::from(x0 + wpx - u(10.) - nx) - kw - 6. * s;
            p.text(&x.cols.join(", "), mono, 12.5 * s, ink, nx, cy, Some(max), false);
        }
    }
}

fn paint_mini(mm: MiniMap, rects: &[(Rect, u32, bool)], view: Rect, bounds: Bounds<Pixels>, window: &mut Window) {
    let o = bounds.origin;
    for &(r, hue, sel) in rects {
        let x = o.x + px(mm.ox + (r.x - mm.b.x) * mm.k);
        let y = o.y + px(mm.oy + (r.y - mm.b.y) * mm.k);
        let c = if sel { Hsla::from(rgb(hue)) } else { with_a(rgb(hue), 0.6) };
        window.paint_quad(fill(Bounds { origin: point(x, y), size: size(px((r.w * mm.k).max(1.)), px((r.h * mm.k).max(0.75))) }, c));
    }
    let vb = Bounds {
        origin: point(o.x + px(mm.ox + (view.x - mm.b.x) * mm.k), o.y + px(mm.oy + (view.y - mm.b.y) * mm.k)),
        size: size(px(view.w * mm.k), px(view.h * mm.k)),
    };
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        window.paint_quad(quad(vb, px(2.), with_a(colors::focus(), 0.08), px(1.5), Hsla::from(colors::focus()), BorderStyle::Solid));
    });
}

// ---- render -----------------------------------------------------------

impl DiagramView {
    fn header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let focusing = self.focus_st.as_ref().map(|f| (f.depth, self.model.nodes[f.center].name.clone()));
        let ready = matches!(self.phase, Phase::Ready);
        let views = (0..self.model.nodes.len()).filter(|&i| self.model.nodes[i].view && self.graph.shown.get(i).copied().unwrap_or(false)).count();
        let vsep = || div().w(px(1.)).h(px(22.)).mx(px(6.)).bg(colors::border());
        let sel = self.sel.is_some();
        let mut bar = h_flex()
            .id("dm-head")
            .flex_shrink_0()
            .h(px(50.))
            .pl(px(14.))
            .pr(px(8.))
            .gap_1()
            .border_b_1()
            .border_color(colors::border())
            .bg(colors::bg_base())
            .child(
                h_flex()
                    .h(px(28.))
                    .gap_2()
                    .mr(px(10.))
                    .child(icons::network().size(px(18.)).text_color(colors::text()))
                    .child(div().text_size(px(15.)).line_height(px(20.)).font_weight(FontWeight::SEMIBOLD).child("ER diagram"))
                    .child(div().w(px(1.)).h(px(16.)).mx(px(2.)).bg(colors::border()))
                    .child({
                        // A long name is cut with "…" so the tools stay on
                        // screen; the whole name is in the tooltip.
                        let name = self.place.database.clone().unwrap_or_else(|| self.place.conn_name.clone());
                        let tip = format!("{} › {}", self.place.conn_name, name);
                        h_flex()
                            .id("dm-db")
                            .debug_selector(|| "dm-db".into())
                            .min_w_0()
                            .gap(px(6.))
                            .text_size(px(ts::BODY))
                            .line_height(px(20.))
                            .text_color(colors::text())
                            .child(icons::database().size(px(15.)).flex_shrink_0().text_color(colors::text_muted()))
                            .child(div().max_w(px(DB_NAME_MAX)).overflow_hidden().whitespace_nowrap().text_ellipsis().child(name))
                            .tooltip(move |w, cx| Tooltip::new(tip.clone()).build(w, cx))
                    })
                    .when(self.place.env != Environment::Local, |d| d.child(env_word(self.place.env))),
            );
        if ready {
            bar = bar
                .child(self.find_box(cx))
                .child(vsep())
                .child(
                    button("dm-fit")
                        .debug_selector(|| "dm-fit".into())
                        .ghost()
                        .small()
                        .icon(icons::fit())
                        .label("Fit all")
                        .tooltip("Fit all (0)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.fit_all(true);
                            cx.notify();
                        })),
                )
                .child(
                    button("dm-zoom-out")
                        .debug_selector(|| "dm-zoom-out".into())
                        .ghost()
                        .small()
                        .icon(icons::minus())
                        .tooltip("Zoom out (−)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.zoom_center(0.8);
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .debug_selector(|| "dm-zoom".into())
                        .min_w(px(46.))
                        .text_center()
                        .text_size(px(ts::SMALL))
                        .text_color(colors::text_soft())
                        .child(format!("{}%", (self.s * 100.).round())),
                )
                .child(
                    button("dm-zoom-in")
                        .debug_selector(|| "dm-zoom-in".into())
                        .ghost()
                        .small()
                        .icon(icons::plus())
                        .tooltip("Zoom in (+)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.zoom_center(1.25);
                            cx.notify();
                        })),
                )
                .child(vsep())
                .child(self.show_menu(cx));
            match &focusing {
                None => {
                    bar = bar
                        .child(
                            button("dm-focus")
                                .debug_selector(|| "dm-focus".into())
                                .ghost()
                                .small()
                                .icon(icons::locate())
                                .label("Focus")
                                .disabled(!sel)
                                .when(!sel, |b| b.cursor_default())
                                .tooltip(if sel { "Only the selected table and its neighbours (f)" } else { "Select a table first" })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(s) = this.sel {
                                        this.enter_focus(s);
                                        cx.notify();
                                    }
                                })),
                        )
                        .child(
                            button("dm-tidy")
                                .debug_selector(|| "dm-tidy".into())
                                .ghost()
                                .small()
                                .icon(icons::tidy())
                                .label("Tidy up")
                                .tooltip("Lay the map out again")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.tidy(cx);
                                    cx.notify();
                                })),
                        )
                        .child(self.move_switch(cx));
                }
                Some((depth, name)) => {
                    let depth = *depth;
                    bar = bar.child(
                        h_flex()
                            .debug_selector(|| "dm-focus-bar".into())
                            .h(px(30.))
                            .pl(px(10.))
                            .pr_1()
                            .gap(px(6.))
                            .rounded(px(6.))
                            .bg(focus_soft())
                            .text_color(colors::focus())
                            .whitespace_nowrap()
                            // Words thin, the table name strong: it is what the bar is about.
                            .font_weight(FontWeight::NORMAL)
                            .child(h_flex().gap_1().child("Focus on").child(div().font_weight(FontWeight::BOLD).child(name.clone())))
                            .child(div().opacity(0.8).child("· steps"))
                            .child(
                                button("dm-less")
                                    .ghost()
                                    .xsmall()
                                    .icon(icons::minus())
                                    .tooltip("Fewer steps")
                                    .disabled(depth <= 1)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_depth(depth - 1);
                                        cx.notify();
                                    })),
                            )
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(depth.to_string()))
                            .child(
                                button("dm-more")
                                    .ghost()
                                    .xsmall()
                                    .icon(icons::plus())
                                    .tooltip("More steps")
                                    .disabled(depth >= 4)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_depth(depth + 1);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                button("dm-leave")
                                    .debug_selector(|| "dm-leave".into())
                                    .ghost()
                                    .xsmall()
                                    .label("Leave focus")
                                    .tooltip("Esc")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.exit_focus(false);
                                        cx.notify();
                                    })),
                            ),
                    );
                }
            }
        }
        bar = bar.child(div().flex_1());
        if ready && focusing.is_none() {
            bar = bar.child(
                div()
                    .debug_selector(|| "dm-count".into())
                    .mr_2()
                    .whitespace_nowrap()
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .child(format!(
                        "{} tables · {} {} · {} {}",
                        super::details_tab::count(self.model.tables() as u64),
                        views,
                        if views == 1 { "view" } else { "views" },
                        super::details_tab::count(self.graph.keys() as u64),
                        if self.graph.keys() == 1 { "key" } else { "keys" },
                    )),
            );
        }
        bar.child(
            button("dm-close")
                .debug_selector(|| "dm-close".into())
                .ghost()
                .icon(icons::close())
                .tooltip("Close (Esc)")
                .on_click(cx.listener(|this, _, w, cx| this.close(w, cx))),
        )
    }

    fn move_switch(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.can_move.get();
        h_flex()
            .id("dm-move")
            .debug_selector(|| "dm-move".into())
            .h(px(28.))
            .px_2()
            .gap(px(7.))
            .rounded(px(6.))
            .cursor_pointer()
            .whitespace_nowrap()
            .text_size(px(ts::SMALL))
            .text_color(colors::text())
            .hover(|d| d.bg(colors::bg_selected()))
            .child(icons::move_tables().size(px(14.)).text_color(colors::text_soft()))
            .child("Move tables")
            .child(toggle(on))
            .tooltip(move |w, cx| {
                Tooltip::new(if on {
                    "On: drag a table to move it; drag the background to move the map"
                } else {
                    "Off: every drag moves the map. Turn on to move tables."
                })
                .build(w, cx)
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.can_move.set(!this.can_move.get());
                cx.notify();
            }))
    }

    fn find_box(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = !self.sug.is_empty() || !self.find.read(cx).value().trim().is_empty();
        let q = self.find.read(cx).value().trim().to_string();
        let mut list = v_flex()
            .debug_selector(|| "dm-sug".into())
            .absolute()
            .top(px(34.))
            .left_0()
            .w(px(310.))
            .p_1()
            .rounded(px(8.))
            .border_1()
            .border_color(colors::border())
            .bg(colors::bg_elevated())
            .shadow_lg()
            .occlude();
        if self.sug.is_empty() {
            list = list.child(
                div().h(px(30.)).px_2().flex().items_center().text_color(colors::text_muted()).child(format!("No table named like \u{201c}{q}\u{201d}")),
            );
        }
        for (i, &id) in self.sug.iter().enumerate() {
            let n = &self.model.nodes[id];
            let on = i == self.sug_ix;
            list = list.child(
                h_flex()
                    .id(("dm-sug", i))
                    .debug_selector(move || format!("dm-sug-{i}"))
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .rounded(px(5.))
                    .cursor_pointer()
                    .when(on, |d| d.bg(colors::bg_selected()))
                    .hover(|d| d.bg(colors::bg_selected()))
                    .child(if n.view { icons::view() } else { icons::table() }.size(px(14.)).text_color(colors::text_muted()))
                    .child(div().flex_1().min_w_0().truncate().child(n.name.clone()))
                    .child(div().text_size(px(ts::SMALL)).text_color(colors::text_muted()).child(self.model.schemas[n.schema].name.clone()))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, w, cx| {
                        cx.stop_propagation();
                        this.pick_sug(i, w, cx);
                    })),
            );
        }
        div()
            .relative()
            .w(px(250.))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                match ev.keystroke.key.as_str() {
                    "down" | "up" if !this.sug.is_empty() => {
                        let n = this.sug.len();
                        this.sug_ix = if ev.keystroke.key == "down" { (this.sug_ix + 1).min(n - 1) } else { this.sug_ix.saturating_sub(1) };
                    }
                    "escape" => {
                        this.find.update(cx, |s, cx| s.set_value("", window, cx));
                        this.sug.clear();
                        window.focus(&this.focus, cx);
                    }
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .child(
                Input::new(&self.find)
                    .small()
                    .prefix(icons::search().size(px(14.)).text_color(colors::text_muted()))
                    .suffix(kbd("/")),
            )
            .when(open, |d| d.child(deferred(list).with_priority(2)))
    }

    fn show_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let o = self.opts;
        let row = |key: &'static str, title: &'static str, about: &'static str, on: bool, cx: &mut Context<Self>| {
            h_flex()
                .id(key)
                .debug_selector(move || format!("dm-show-{key}"))
                .gap(px(10.))
                .px_2()
                .py(px(7.))
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|d| d.bg(colors::bg_selected()))
                .child(
                    v_flex()
                        .flex_1()
                        .child(div().text_color(colors::text()).child(title))
                        .child(div().text_size(px(ts::SMALL)).text_color(colors::text_muted()).child(about)),
                )
                .child(toggle(on))
                .on_click(cx.listener(move |this, _, _, cx| {
                    match key {
                        "keys" => this.opts.keys_only = !this.opts.keys_only,
                        "indexes" => this.opts.indexes = !this.opts.indexes,
                        "views" => this.opts.views = !this.opts.views,
                        _ => this.opts.xlines = !this.opts.xlines,
                    }
                    if key != "xlines" {
                        this.relayout();
                    }
                    cx.notify();
                }))
        };
        let pop = v_flex()
            .debug_selector(|| "dm-show-pop".into())
            .absolute()
            .top(px(38.))
            .left_0()
            .w(px(300.))
            .p(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(colors::border())
            .bg(colors::bg_elevated())
            .shadow_lg()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(row("keys", "Keys only", "Boxes list only key columns", o.keys_only, cx))
            .child(row("indexes", "Indexes", "At the end of each box", o.indexes, cx))
            .child(row("views", "Views", "Dashed, with lines to what they read", o.views, cx))
            .child(row("xlines", "Lines between schemas", "One line per pair, along the gaps", o.xlines, cx));
        div()
            .relative()
            .child(
                button("dm-show")
                    .debug_selector(|| "dm-show".into())
                    .ghost()
                    .small()
                    .selected(self.show_open)
                    .icon(icons::workspace())
                    .label("Show")
                    .dropdown_caret(true)
                    .tooltip("What the map shows")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_open = !this.show_open;
                        cx.notify();
                    })),
            )
            .when(self.show_open, |d| d.child(deferred(pop).with_priority(2)))
    }

    fn side_card(&self, id: usize, max_h: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let n = &self.model.nodes[id];
        let m = &self.model;
        let outs: Vec<usize> = if n.view { n.reads.clone() } else { n.refs.iter().map(|r| r.to).filter(|&x| x != id).collect() };
        let ins: Vec<usize> = n.kids.iter().copied().filter(|&x| x != id).collect();
        let link = |i: usize, x: usize, cx: &mut Context<Self>| {
            let o = &m.nodes[x];
            h_flex()
                .gap(px(6.))
                .px(px(14.))
                .py(px(3.))
                .font_family(crate::fonts::mono())
                .text_size(px(12.5))
                .line_height(px(18.))
                .text_color(colors::text_soft())
                .child(icons::table().size(px(12.)).text_color(colors::text_muted()))
                .child(
                    h_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .id(("dm-go", i * 100_000 + x))
                                .min_w_0()
                                .truncate()
                                .text_color(colors::focus())
                                .cursor_pointer()
                                .hover(|d| d.underline())
                                .child(o.name.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.go_to(x);
                                    cx.notify();
                                })),
                        )
                        .when(o.schema != n.schema, |d| d.child(div().text_color(colors::text_muted()).child(m.schemas[o.schema].name.clone()))),
                )
        };
        let sec = |t: String| {
            div()
                .mt_1()
                .px(px(14.))
                .pt(px(6.))
                .pb(px(2.))
                .border_t_1()
                .border_color(line2())
                .text_size(px(ts::SMALL))
                .text_color(colors::text_muted())
                .child(t)
        };
        let mut body = v_flex()
            .child(
                h_flex()
                    .gap_2()
                    .pt(px(12.))
                    .pr(px(10.))
                    .pb_1()
                    .pl(px(14.))
                    .child(if n.view { icons::view() } else { icons::table() }.size(px(16.)).text_color(colors::text_soft()))
                    .child(div().flex_1().min_w_0().truncate().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child(n.name.clone()))
                    .child(
                        button("dm-card-x")
                            .debug_selector(|| "dm-card-close".into())
                            .ghost()
                            .xsmall()
                            .icon(icons::close())
                            .tooltip("Close")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select(None);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .px(px(14.))
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_muted())
                    .child(format!("{} · {}", m.schemas[n.schema].name, if n.view { "View" } else { "Table" })),
            );
        if n.rows.is_some() || n.bytes.is_some() {
            let fact = |a: String, b: &'static str| {
                h_flex().gap(px(3.)).whitespace_nowrap().child(div().text_color(colors::text()).font_weight(FontWeight::SEMIBOLD).child(a)).child(b)
            };
            body = body.child(
                h_flex()
                    .gap_3()
                    .px(px(14.))
                    .py(px(10.))
                    .text_size(px(ts::SMALL))
                    .text_color(colors::text_soft())
                    .when_some(n.rows, |d, r| d.child(fact(format!("≈ {}", super::details_tab::count(r)), "rows")))
                    .when_some(n.bytes, |d, b| d.child(fact(super::details_tab::bytes(b), "")))
                    .child(fact(n.cols.len().to_string(), "columns")),
            );
        } else {
            body = body.child(div().h(px(8.)));
        }
        let verb = if n.view { "Reads" } else { "Points at" };
        body = body.child(sec(if outs.is_empty() { "Points at no other table".into() } else { format!("{verb} {}", outs.len()) }));
        for &x in &outs {
            body = body.child(link(0, x, cx));
        }
        if !n.view {
            body = body.child(sec(if ins.is_empty() { "No table points at it".into() } else { format!("Pointed at by {}", ins.len()) }));
            for &x in ins.iter().take(8) {
                body = body.child(link(1, x, cx));
            }
            if ins.len() > 8 {
                body = body.child(div().px(px(14.)).py(px(3.)).text_size(px(12.5)).text_color(colors::text_muted()).child(format!("and {} more", ins.len() - 8)));
            }
        }
        if !n.indexes.is_empty() {
            body = body.child(sec(format!("Indexes {}", n.indexes.len())));
            for x in &n.indexes {
                body = body.child(
                    h_flex()
                        .gap(px(6.))
                        .px(px(14.))
                        .py(px(3.))
                        .font_family(crate::fonts::mono())
                        .text_size(px(12.5))
                        .line_height(px(18.))
                        .text_color(colors::text_soft())
                        .child(match x.kind {
                            IxKind::Primary => icons::key().size(px(12.)).text_color(colors::warn()).into_any_element(),
                            IxKind::Unique => u_badge().into_any_element(),
                            IxKind::Index => icons::index_order().size(px(12.)).text_color(colors::text_muted()).into_any_element(),
                        })
                        .child(div().id(SharedString::from(format!("dm-ix-{}", x.name))).flex_1().min_w_0().truncate().child(x.cols.join(", ")).tooltip({
                            let n = x.name.clone();
                            move |w, cx| Tooltip::new(n.clone()).build(w, cx)
                        }))
                        .child(div().text_color(colors::text_muted()).child(match x.kind {
                            IxKind::Primary => "primary",
                            IxKind::Unique => "unique",
                            IxKind::Index => "",
                        })),
                );
            }
        }
        body = body.child(
            h_flex()
                .gap(px(6.))
                .px(px(12.))
                .pt(px(10.))
                .pb(px(12.))
                .mt_2()
                .border_t_1()
                .border_color(line2())
                .child(if self.focused_on() == Some(id) {
                    button("dm-card-leave")
                        .debug_selector(|| "dm-card-leave".into())
                        .outline()
                        .small()
                        .icon(icons::leave_focus())
                        .label("Leave focus")
                        .tooltip("Back to the whole map (f or Esc)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.exit_focus(false);
                            cx.notify();
                        }))
                } else {
                    button("dm-card-focus")
                        .debug_selector(|| "dm-card-focus".into())
                        .outline()
                        .small()
                        .icon(icons::locate())
                        .label("Focus")
                        .tooltip(if self.in_focus() { "Focus on this table instead (f)" } else { "Only this table and its neighbours (f)" })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.enter_focus(id);
                            cx.notify();
                        }))
                })
                .child(
                    button("dm-card-open")
                        .debug_selector(|| "dm-card-open".into())
                        .outline()
                        .small()
                        .icon(icons::open_tab())
                        .label("Open details")
                        .tooltip("Columns, indexes, relations, DDL and data, in a Details tab")
                        .on_click(cx.listener(move |this, _, w, cx| this.open_details(id, w, cx))),
                ),
        );
        div()
            .id("dm-card")
            .debug_selector(|| "dm-card".into())
            .absolute()
            .right(px(56.))
            .top(px(12.))
            .w(px(280.))
            .max_h(px(max_h))
            .rounded(px(10.))
            .border_1()
            .border_color(colors::border())
            .bg(colors::bg_elevated())
            .shadow_lg()
            .overflow_hidden()
            .flex()
            .flex_col()
            .occlude()
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(scroll_box("dm-card-scroll", body))
    }

    fn stub_view(&self, sc: &StubCard, cx: &mut Context<Self>) -> impl IntoElement {
        let m = &self.model;
        let row = |k: usize, o: usize, key: bool, cx: &mut Context<Self>| {
            let n = &m.nodes[o];
            h_flex()
                .id(("dm-stub", k))
                .debug_selector(move || format!("dm-stub-{k}"))
                .group("stub-row")
                .h(px(28.))
                .mx_1()
                .px_2()
                .gap_2()
                .rounded(px(6.))
                .cursor_pointer()
                .hover(|d| d.bg(colors::bg_selected()))
                .child(div().size(px(7.)).rounded_full().flex_shrink_0().bg(rgb(m.schemas[n.schema].hue)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::text())
                        .group_hover("stub-row", |d| d.text_color(colors::focus()))
                        .child(n.name.clone()),
                )
                .when(!key, |d| {
                    d.child(
                        div()
                            .px_1()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(colors::border())
                            .line_height(px(16.))
                            .text_size(px(12.5))
                            .text_color(colors::text_muted())
                            .child("view"),
                    )
                })
                .child(div().text_size(px(12.5)).text_color(colors::text_muted()).child(m.schemas[n.schema].name.clone()))
                .child(
                    div()
                        .opacity(0.)
                        .group_hover("stub-row", |d| d.opacity(1.))
                        .child(icons::chevron_right().size(px(13.)).text_color(colors::text_muted())),
                )
                .tooltip({
                    let t = format!("Go to {}.{}", m.schemas[n.schema].name, n.name);
                    move |w, cx| Tooltip::new(t.clone()).build(w, cx)
                })
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.go_to(o);
                    cx.notify();
                }))
        };
        let head = |t: &'static str, icon: &'static str, n: usize, first: bool| {
            h_flex()
                .gap(px(6.))
                .px(px(12.))
                .text_size(px(12.5))
                .text_color(colors::text_muted())
                .when(first, |d| d.h(px(26.)))
                .when(!first, |d| d.mt_1().pt_1().h(px(30.)).border_t_1().border_color(line2()))
                .mb(px(1.))
                .child(Icon::empty().path(SharedString::from(format!("icons/{icon}.svg"))).size(px(14.)))
                .child(t)
                .child(div().flex_1())
                .child(n.to_string())
        };
        let mut c = v_flex()
            .debug_selector(|| "dm-stubs".into())
            .absolute()
            .left(px(sc.at.x))
            .top(px(sc.at.y))
            .w(px(sc.w))
            .py_1()
            .rounded(px(10.))
            .border_1()
            .border_color(box_border())
            .bg(colors::bg_elevated())
            .shadow_lg()
            .whitespace_nowrap()
            .text_size(px(13.))
            .occlude();
        if !sc.outs.is_empty() {
            c = c.child(head("Points at", "arrow-right", sc.outs.len(), true));
            for (i, &(o, key)) in sc.outs.iter().enumerate() {
                c = c.child(row(i, o, key, cx));
            }
        }
        if !sc.ins.is_empty() {
            c = c.child(head("Pointed at by", "arrow-left", sc.ins.len(), sc.outs.is_empty()));
            for (i, &(o, key)) in sc.ins.iter().enumerate() {
                c = c.child(row(1000 + i, o, key, cx));
            }
        }
        c
    }

    fn info_panel(&self, now: Instant, max_h: f32, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let el = self.info_at.map(|a| now.duration_since(a).as_secs_f32() * 1000.).unwrap_or(1e9);
        let k = if self.info_open { ease(el / 320.) } else { 1. - ease(el / 220.) };
        if k <= 0.001 {
            return None;
        }
        let item = |i: usize, sym: AnyElement, title: &'static str, about: &'static str| {
            let ik = if self.info_open { ease(((el - 60. - i as f32 * 18.) / 200.).clamp(0., 1.)) } else { 1. };
            h_flex()
                .items_start()
                .gap(px(10.))
                .py(px(6.))
                .opacity(ik)
                .mt(px(4. * (1. - ik)))
                .child(h_flex().w(px(46.)).h(px(20.)).flex_shrink_0().justify_center().child(sym))
                .child(
                    v_flex()
                        .min_w_0()
                        .flex_1()
                        .child(div().line_height(px(20.)).text_color(colors::text()).child(title))
                        .child(div().mt(px(2.)).text_size(px(12.5)).line_height(px(17.5)).text_color(colors::text_muted()).child(about)),
                )
        };
        let h3 = |t: &'static str| div().mb(px(10.)).text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).text_color(colors::text()).child(t);
        let grp = |first: bool| v_flex().when(!first, |d| d.mt(px(12.)).pt(px(12.)).border_t_1().border_color(line2()));
        let key_row = |k: AnyElement, t: &'static str| {
            h_flex()
                .items_start()
                .gap(px(10.))
                .child(h_flex().w(px(86.)).h(px(18.)).flex_shrink_0().child(k))
                .child(div().flex_1().min_w_0().line_height(px(18.)).text_color(colors::text_soft()).child(t))
        };
        let word = |t: &'static str| div().text_color(colors::text_soft()).child(t).into_any_element();
        let line_sym = |kind: u8| -> AnyElement {
            let c = edge_ink();
            canvas(|_, _, _| (), move |b, _, window, _| {
                let o = b.origin;
                let p = |x: f32, y: f32| point(o.x + px(x), o.y + px(y));
                let mut pb = PathBuilder::stroke(px(if kind == 2 { 1.6 } else { 1.4 }));
                if kind == 1 {
                    pb = pb.dash_array(&[px(4.), px(3.)]);
                }
                match kind {
                    0 => {
                        pb.move_to(p(4., 10.));
                        pb.line_to(p(40., 10.));
                        pb.move_to(p(8., 5.));
                        pb.line_to(p(8., 15.));
                        pb.move_to(p(30., 10.));
                        pb.line_to(p(40., 5.));
                        pb.move_to(p(30., 10.));
                        pb.line_to(p(40., 15.));
                    }
                    1 => {
                        pb.move_to(p(4., 10.));
                        pb.line_to(p(40., 10.));
                    }
                    _ => {
                        pb.move_to(p(4., 3.));
                        pb.line_to(p(4., 10.));
                        pb.curve_to(p(8., 14.), p(4., 14.));
                        pb.line_to(p(36., 14.));
                        pb.curve_to(p(40., 18.), p(40., 14.));
                    }
                }
                if let Ok(path) = pb.build() {
                    window.paint_path(path, Hsla::from(c));
                }
            })
            .w(px(44.))
            .h(px(20.))
            .into_any_element()
        };
        let pill = |dashed: bool| -> AnyElement {
            let d = div().w(px(40.)).h(px(16.)).rounded(px(8.)).border_1();
            if dashed {
                d.border_dashed().border_color(colors::text_muted()).bg(colors::bg_base()).into_any_element()
            } else {
                d.bg(tint(0x2b59c3, 0.2)).border_color(tint(0x2b59c3, 0.45)).into_any_element()
            }
        };
        // 2 px less than the panel: its border.
        let inner = v_flex()
            .w(px(338.))
            .flex_shrink_0()
            .pt(px(14.))
            .px(px(16.))
            .pb(px(12.))
            .text_size(px(12.5))
            .child(
                grp(true)
                    .child(h3("Moving around"))
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .child(key_row(word("Scroll"), "Zoom where the pointer is. Lines, names and columns show as you get closer."))
                            .child(key_row(word("Drag"), "Move the map"))
                            .child(key_row(word("Move tables"), "Switch it on to drag tables; they stay where you put them"))
                            .child(key_row(word("Click a table"), "Its card: rows, size, links, indexes"))
                            .child(key_row(kbd("/").into_any_element(), "Find a table"))
                            .child(key_row(kbd("0").into_any_element(), "Fit all"))
                            .child(key_row(kbd("f").into_any_element(), "Focus on the selected table, again to leave"))
                            .child(key_row(kbd("Esc").into_any_element(), "Close, leave focus, clear")),
                    ),
            )
            .child(
                grp(false)
                    .child(h3("Columns"))
                    .child(item(0, icons::key().size(px(15.)).text_color(colors::warn()).into_any_element(), "Primary key", "The column that names each row"))
                    .child(item(1, icons::link().size(px(15.)).text_color(colors::focus()).into_any_element(), "Points at", "Holds the key of a row in another table"))
                    .child(item(
                        2,
                        div().size(px(7.)).rounded_full().border(px(1.5)).border_color(colors::text_muted()).into_any_element(),
                        "Indexed",
                        "In an index, so looking it up is fast",
                    ))
                    .child(item(3, u_badge().into_any_element(), "Unique index", "No two rows may share the value")),
            )
            .child(
                grp(false)
                    .child(h3("Lines"))
                    .child(item(
                        4,
                        line_sym(0),
                        "Key between two tables",
                        "The bar end is the table pointed at (one row). The forked end is the table that points (many rows).",
                    ))
                    .child(item(5, line_sym(1), "View reads a table", "Dashed: the view's query uses that table"))
                    .child(item(6, line_sym(2), "Between two schemas", "One line per pair, along the gaps. Point at it to see the keys.")),
            )
            .child(
                grp(false)
                    .child(h3("Tables"))
                    .child(item(7, pill(false), "Table", "Its colour is its schema. Zoom in past 85 % to see columns."))
                    .child(item(8, pill(true), "View", "Dashed border"))
                    .child(item(9, div().text_color(colors::text_muted()).child("↗ 2").into_any_element(), "Keys to other schemas", "Point at the table to list them")),
            );
        let w = lerp(34., 340., k);
        Some(
            div()
                .id("dm-info")
                .debug_selector(|| "dm-info".into())
                .absolute()
                .right(px(12.))
                .top(px(54.))
                .w(px(w))
                .max_h(px(lerp(34., max_h, k)))
                .opacity(k.min(1.).max(0.).powf(0.6))
                .rounded(px(12.))
                .border_1()
                .border_color(colors::border())
                .bg(colors::bg_elevated())
                .shadow_lg()
                .overflow_hidden()
                .flex()
                .flex_col()
                .occlude()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll(|_, _, cx| cx.stop_propagation())
                .child(scroll_box("dm-info-scroll", h_flex().justify_end().child(inner)))
                .when(!self.info_open, |d| d.on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, _| {}))),
        )
    }
}

/// The part of a floating card that scrolls, with a visible scroll bar. The
/// card around it holds the place, the frame and the maximum height.
fn scroll_box(id: &'static str, body: impl IntoElement) -> impl IntoElement {
    div().flex_1().min_h_0().overflow_hidden().child(v_flex().id(id).size_full().child(body).overflow_y_scrollbar())
}

/// The widest the database name gets in the header before it is cut.
const DB_NAME_MAX: f32 = 200.;

fn toggle(on: bool) -> Div {
    div()
        .flex_shrink_0()
        .w(px(30.))
        .h(px(18.))
        .rounded(px(9.))
        .relative()
        .bg(if on { colors::focus() } else { mix(colors::border(), colors::text_muted(), 0.35) })
        .child(div().absolute().top(px(2.)).left(px(if on { 14. } else { 2. })).size(px(14.)).rounded_full().bg(colors::bg_base()))
}

fn kbd(k: &'static str) -> Div {
    div()
        .flex_none()
        .px(px(4.))
        .rounded(px(4.))
        .border_1()
        .border_color(colors::border())
        .bg(colors::bg_base())
        .text_size(px(12.5))
        .line_height(px(16.))
        .text_color(colors::text_soft())
        .child(k)
}

fn u_badge() -> Div {
    div()
        .px(px(3.))
        .rounded(px(3.))
        .border_1()
        .border_color(colors::border())
        .text_size(px(10.5))
        .line_height(px(14.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(colors::text_soft())
        .child("U")
}

impl Render for DiagramView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.tick();
        let now = Instant::now();
        let (vw, vh) = self.vp_size();
        let ready = matches!(self.phase, Phase::Ready);
        if ready && !self.fitted && self.vp.get().size.width > px(10.) {
            self.fitted = true;
            self.fit_all(false);
        }
        if ready && self.opts.xlines && !self.in_focus() {
            let frames: Vec<Option<Rect>> = self.frame_rects().into_iter().map(|f| f.map(|(r, _)| r)).collect();
            self.xlines = route_xl(&self.graph, &self.main.frows, &frames, self.s, self.t);
        } else {
            self.xlines.clear();
        }
        if busy {
            window.request_animation_frame();
        }
        let entity = cx.entity().downgrade();
        let vp_cell = self.vp.clone();
        let stub = if ready { self.stub_card(window) } else { None };
        let pic = ready.then(|| Rc::new(self.picture(stub.as_ref())));
        let cursor = match &self.drag {
            Some(d) if d.moved => CursorStyle::ClosedHand,
            _ if self.hl.is_some() && self.hl != self.sel && self.can_move.get() => CursorStyle::OpenHand,
            _ if self.hl.is_some() && self.hl != self.sel => CursorStyle::PointingHand,
            _ => CursorStyle::Arrow,
        };
        let map = canvas(
            move |b, window, _| {
                if vp_cell.get() != b {
                    vp_cell.set(b);
                    window.refresh();
                }
                window.insert_hitbox(b, HitboxBehavior::Normal)
            },
            move |b, hitbox, window, cx| {
                window.set_cursor_style(cursor, &hitbox);
                window.with_content_mask(Some(ContentMask { bounds: b }), |window| match &pic {
                    Some(pic) => paint_pic(pic, b, window, cx),
                    None => window.paint_quad(fill(b, colors::bg_panel())),
                });
                let hb = hitbox.clone();
                let e = entity.clone();
                window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left && hb.is_hovered(window) {
                        let _ = e.update(cx, |this, cx| this.mouse_down(ev.position, cx));
                    }
                });
                let e = entity.clone();
                let hm = hitbox.clone();
                window.on_mouse_event(move |ev: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble {
                        let over = hm.is_hovered(window);
                        let _ = e.update(cx, |this, cx| this.mouse_move(ev.position, ev.pressed_button == Some(MouseButton::Left), over, cx));
                    }
                });
                let e = entity.clone();
                window.on_mouse_event(move |ev: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble && ev.button == MouseButton::Left {
                        let _ = e.update(cx, |this, cx| this.mouse_up(cx));
                    }
                });
                let hb = hitbox;
                let e = entity.clone();
                window.on_mouse_event(move |ev: &ScrollEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && hb.is_hovered(window) {
                        let _ = e.update(cx, |this, cx| this.wheel(ev, cx));
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let mut vp = div().id("dm-vp").debug_selector(|| "dm-vp".into()).relative().flex_1().min_h_0().overflow_hidden().child(map);
        match &self.phase {
            Phase::Reading | Phase::Laying(_) => {
                let text = match self.phase {
                    Phase::Laying(n) => format!("Laying out {} tables…", super::details_tab::count(n as u64)),
                    _ => "Reading the schema…".to_owned(),
                };
                vp = vp.child(
                    v_flex()
                        .debug_selector(|| "dm-loading".into())
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap(px(10.))
                        .bg(colors::bg_panel())
                        .text_color(colors::text_soft())
                        .child(text)
                        .child(div().w(px(260.)).h(px(6.)).rounded(px(3.)).bg(colors::bg_selected()).child(div().h_full().w(px(98.)).rounded(px(3.)).bg(colors::text_muted())))
                        .child(div().text_size(px(ts::SMALL)).text_color(colors::text_muted()).child("The map shows when it is ready.")),
                );
            }
            Phase::Failed(e) => {
                vp = vp.child(
                    v_flex()
                        .debug_selector(|| "dm-failed".into())
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap_3()
                        .bg(colors::bg_panel())
                        .child(h_flex().gap_2().text_color(colors::error_text()).child(icons::error().size(px(16.))).child("Could not read the schema"))
                        .child(div().max_w(px(560.)).text_center().text_color(colors::text_soft()).child(e.clone()))
                        .child(
                            button("dm-retry")
                                .debug_selector(|| "dm-retry".into())
                                .outline()
                                .small()
                                .icon(icons::reconnect())
                                .label("Try again")
                                .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                        ),
                );
            }
            Phase::Ready if self.model.nodes.is_empty() => {
                vp = vp.child(
                    v_flex()
                        .debug_selector(|| "dm-empty".into())
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .text_color(colors::text_soft())
                        .child(icons::table().size(px(24.)).text_color(colors::text_muted()))
                        .child("No tables in this database yet")
                        .child(div().text_size(px(ts::SMALL)).text_color(colors::text_muted()).child("Tables you create show here.")),
                );
            }
            Phase::Ready => {
                if self.graph.keys() == 0 {
                    let text = if self.place.engine == Engine::ClickHouse {
                        "ClickHouse has no foreign keys, so there are no lines. Tables sit in their schemas."
                    } else {
                        "No foreign keys here, so there are no lines. Tables sit in their schemas."
                    };
                    vp = vp.child(
                        h_flex()
                            .debug_selector(|| "dm-nokeys".into())
                            .absolute()
                            .top(px(12.))
                            .left_0()
                            .right_0()
                            .justify_center()
                            .child(
                                h_flex()
                                    .gap(px(7.))
                                    .px_3()
                                    .py(px(6.))
                                    .rounded(px(7.))
                                    .border_1()
                                    .border_color(colors::border())
                                    .bg(colors::bg_elevated())
                                    .text_color(colors::text_soft())
                                    .occlude()
                                    .child(icons::info().size(px(14.)))
                                    .child(text),
                            ),
                    );
                }
                if let Some(sc) = &stub {
                    vp = vp.child(self.stub_view(sc, cx));
                }
                // Overview, bottom right.
                if let Some(mm) = self.mini_map() {
                    let rects: Vec<(Rect, u32, bool)> = self
                        .shown_ids()
                        .into_iter()
                        .filter_map(|id| {
                            let p = self.cur_pos(id)?;
                            Some((Rect { x: p.x, y: p.y, w: W, h: self.cur_h(id) }, self.model.schemas[self.model.nodes[id].schema].hue, self.sel == Some(id)))
                        })
                        .collect();
                    let view = Rect { x: -self.tx / self.s, y: -self.ty / self.s, w: vw / self.s, h: vh / self.s };
                    let cell = self.mini.clone();
                    vp = vp.child(
                        div()
                            .id("dm-mini")
                            .debug_selector(|| "dm-mini".into())
                            .absolute()
                            .right(px(12.))
                            .bottom(px(12.))
                            .w(px(MINI_W))
                            .h(px(MINI_H))
                            .rounded(px(8.))
                            .border_1()
                            .border_color(colors::border())
                            .bg(colors::bg_elevated())
                            .shadow_md()
                            .overflow_hidden()
                            .cursor_pointer()
                            .occlude()
                            .tooltip(|w, cx| Tooltip::new("Overview: click or drag to move there").build(w, cx))
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.mini_drag = true;
                                this.mini_go(ev.position);
                                cx.notify();
                            }))
                            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                                if this.mini_drag && ev.pressed_button == Some(MouseButton::Left) {
                                    this.mini_go(ev.position);
                                    cx.notify();
                                }
                            }))
                            .on_mouse_up(MouseButton::Left, cx.listener(|this, _, _, _| this.mini_drag = false))
                            .on_scroll(|_, _, cx| cx.stop_propagation())
                            .child(
                                canvas(
                                    move |b, _, _| cell.set(b),
                                    move |b, _, window, _| paint_mini(mm, &rects, view, b, window),
                                )
                                .size_full(),
                            ),
                    );
                }
                if let Some(id) = self.sel {
                    vp = vp.child(self.side_card(id, (vh - 180.).max(160.), cx));
                }
                // Info button, top right.
                let pulse = self.pulse_at.map(|a| now.duration_since(a).as_secs_f32() * 1000.).filter(|&e| e < 160.);
                let bs = if pulse.is_some() { 30. } else { 34. };
                let off = (34. - bs) / 2.;
                vp = vp
                    .child(
                        div()
                            .id("dm-info-btn")
                            .debug_selector(|| "dm-info-btn".into())
                            .absolute()
                            .right(px(12. + off))
                            .top(px(12. + off))
                            .size(px(bs))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_1()
                            .cursor_pointer()
                            .shadow_md()
                            .occlude()
                            .when(self.info_open, |d| d.bg(colors::text()).border_color(colors::text()).text_color(colors::bg_base()))
                            .when(!self.info_open, |d| {
                                d.bg(colors::bg_elevated())
                                    .border_color(colors::border())
                                    .text_color(colors::text_soft())
                                    .hover(|d| d.bg(colors::bg_selected()).text_color(colors::text()))
                            })
                            .child(icons::info().size(px(18.)))
                            .tooltip(|w, cx| Tooltip::new("How to use the diagram and what the marks mean (?)").build(w, cx))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_info(None);
                                cx.notify();
                            })),
                    )
                    .children(self.info_panel(now, (vh - 66.).max(120.), cx));
            }
        }
        if let Some(t) = &self.toast {
            let has_undo = t.undo.is_some();
            vp = vp.child(
                h_flex().absolute().bottom(px(18.)).left_0().right_0().justify_center().child(
                    h_flex()
                        .debug_selector(|| "dm-toast".into())
                        .gap(px(10.))
                        .pl(px(12.))
                        .pr(px(if has_undo { 8. } else { 12. }))
                        .py(px(7.))
                        .rounded(px(7.))
                        .bg(colors::text())
                        .text_color(colors::bg_base())
                        .occlude()
                        .child(t.text.clone())
                        .when(has_undo, |d| {
                            d.child(
                                div()
                                    .id("dm-undo")
                                    .debug_selector(|| "dm-undo".into())
                                    .px_2()
                                    .py(px(3.))
                                    .rounded(px(5.))
                                    .cursor_pointer()
                                    .bg(with_a(colors::bg_base(), 0.14))
                                    .hover(|d| d.bg(with_a(colors::bg_base(), 0.26)))
                                    .child("Undo")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(m) = this.toast.take().and_then(|t| t.undo) {
                                            this.undo_tidy(m);
                                        }
                                        cx.notify();
                                    })),
                            )
                        }),
                ),
            );
        }
        v_flex()
            .id("diagram")
            .debug_selector(|| "diagram".into())
            .key_context("Diagram")
            .track_focus(&self.focus)
            // A click anywhere keeps the keys (/, 0, f, Esc) working, unless
            // it goes into the find field.
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                if !this.find.focus_handle(cx).is_focused(window) {
                    window.focus(&this.focus, cx);
                }
            }))
            .on_key_down(cx.listener(Self::on_key))
            .size_full()
            .bg(colors::bg_base())
            .text_color(colors::text())
            .text_size(px(ts::BODY))
            .child(self.header(cx))
            .child(vp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[core::prelude::v1::test]
    fn detail_comes_in_as_you_zoom() {
        // The overview has no lines; they fade in, in-schema ones first.
        assert_eq!(ramp(0.09, EDGES_FROM), 0.);
        assert_eq!(ramp(0.09, XLINES_FROM), 0.);
        assert!(ramp(0.24, EDGES_FROM) > ramp(0.24, XLINES_FROM));
        assert_eq!(ramp(0.4, EDGES_FROM), 1.);
        assert_eq!(ramp(0.4, XLINES_FROM), 1.);
        // ... and all before names show.
        assert!(XLINES_FROM.1 < TEXT_AT);
    }

    #[core::prelude::v1::test]
    fn paths_turn_with_round_corners() {
        let d = elbow(0., 0., 50., 40., 100.);
        assert_eq!(d.len(), 6);
        let flat = elbow(0., 10., 50., 10., 100.);
        assert_eq!(flat.len(), 2);
        let r = round_path(&[pt(0., 0.), pt(0., 50.), pt(80., 50.)], 12.);
        assert!(matches!(r[2], Cmd::Q(..)));
    }
}

#[cfg(test)]
impl DiagramView {
    pub(crate) fn test_ready(&self) -> bool {
        matches!(self.phase, Phase::Ready) && self.fitted
    }

    pub(crate) fn test_names(&self) -> Vec<String> {
        self.model.nodes.iter().map(|n| n.name.clone()).collect()
    }

    pub(crate) fn test_selected(&self) -> Option<String> {
        self.sel.map(|i| self.model.nodes[i].name.clone())
    }

    pub(crate) fn test_in_focus(&self) -> bool {
        self.in_focus()
    }

    fn test_id(&self, name: &str) -> Option<usize> {
        self.model.nodes.iter().position(|n| n.name == name)
    }

    /// Where a table's header is in the window.
    pub(crate) fn test_point_of(&self, name: &str) -> Option<Point<Pixels>> {
        let id = self.test_id(name)?;
        let p = self.cur_pos(id)?;
        let o = self.vp.get().origin;
        Some(point(o.x + px(self.tx + (p.x + 40.) * self.s), o.y + px(self.ty + (p.y + 12.) * self.s)))
    }

    /// Where the user put a table on the main map, if they did.
    pub(crate) fn test_kept(&self, name: &str) -> bool {
        let Some(id) = self.test_id(name) else { return false };
        let key = node_key(&self.model.nodes[id]);
        let m = self.moves.borrow();
        m.pill.contains_key(&key) || m.card.contains_key(&key)
    }

    pub(crate) fn test_query(&self, cx: &App) -> String {
        format!("{}", self.find.read(cx).value())
    }

    pub(crate) fn test_scale(&self) -> f32 {
        self.s
    }
}
