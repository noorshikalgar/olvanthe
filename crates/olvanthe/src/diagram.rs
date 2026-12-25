//! The ER diagram's model and layout (DB-6, docs/design/diagram/mockup.html):
//! plain data and geometry, no drawing. `diagram_view.rs` draws it.
//!
//! Far out every table is a pill in its schema's colour; close up it opens
//! into a box with its columns and indexes. Both pictures are laid out up
//! front, with the same rows of schemas, so zooming never shuffles the map.
//! Inside a schema, tables that point at each other are laid out in layers
//! (what is pointed at on the left), and the lines run square in the gaps
//! between layers, never through a table.

use std::collections::{HashMap, HashSet};

use olv_drivers::{TableDetail, TableKind, TableRef, TableStats};

// ---- sizes (world units: screen pixels at 100 %) ----------------------

pub(crate) const ROW: f32 = 20.;
pub(crate) const HEAD: f32 = 32.;
pub(crate) const PADB: f32 = 6.;
pub(crate) const W: f32 = 256.;
pub(crate) const PH: f32 = 36.;
const LANE: f32 = 12.;
/// Zoom where pills open into boxes, and where boxes close again.
pub(crate) const CARD_AT: f32 = 0.85;
pub(crate) const PILL_AT: f32 = 0.72;
/// Below this, pills are plain colour bars.
pub(crate) const TEXT_AT: f32 = 0.46;
/// From this zoom, the pill under the pointer shows its name.
pub(crate) const HOVER_AT: f32 = 0.30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum M {
    Pill,
    Card,
}

impl M {
    fn gx(self) -> f32 {
        match self {
            M::Pill => 96.,
            M::Card => 124.,
        }
    }
    fn gy(self) -> f32 {
        match self {
            M::Pill => 14.,
            M::Card => 28.,
        }
    }
    fn dummy_h(self) -> f32 {
        match self {
            M::Pill => 8.,
            M::Card => 12.,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Pt {
    pub x: f32,
    pub y: f32,
}

pub(crate) fn pt(x: f32, y: f32) -> Pt {
    Pt { x, y }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn contains(&self, p: Pt) -> bool {
        p.x >= self.x && p.x <= self.x + self.w && p.y >= self.y && p.y <= self.y + self.h
    }
}

pub(crate) fn lerp(a: f32, b: f32, k: f32) -> f32 {
    a + (b - a) * k
}

// ---- model --------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IxKind {
    Primary,
    Unique,
    Index,
}

#[derive(Clone, Debug)]
pub(crate) struct Ix {
    pub name: String,
    pub cols: Vec<String>,
    pub kind: IxKind,
}

#[derive(Clone, Debug)]
pub(crate) struct Col {
    pub name: String,
    pub ty: String,
    pub pk: bool,
    /// The table this column points at.
    pub fk: Option<usize>,
    pub ix: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct Ref {
    /// The first column of the key: where its line starts.
    pub col: String,
    pub to: usize,
    pub to_col: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub table: TableRef,
    pub schema: usize,
    pub name: String,
    pub view: bool,
    pub cols: Vec<Col>,
    pub indexes: Vec<Ix>,
    pub refs: Vec<Ref>,
    /// Views: the tables (and views) its query reads.
    pub reads: Vec<usize>,
    /// Tables whose keys point at this one.
    pub kids: Vec<usize>,
    pub rows: Option<u64>,
    pub bytes: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct Schema {
    pub name: String,
    pub hue: u32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Model {
    pub nodes: Vec<Node>,
    pub schemas: Vec<Schema>,
}

/// Schema colours, in order. Strong enough for a 3 px stripe and a dot.
pub(crate) const HUES: [u32; 10] = [
    0x2b59c3, 0x1f6e3a, 0x8a5200, 0x7a3db8, 0x0e7490, 0xb4261a, 0x9d4b16, 0x4d6b1f, 0xa3336d, 0x4f5b6e,
];

impl Model {
    /// From what the driver read. `home` names the schema of tables without
    /// one (SQLite, ClickHouse): the database's name, or "main".
    pub(crate) fn build(
        tables: Vec<(TableRef, TableDetail)>,
        reads: Vec<(TableRef, TableRef)>,
        stats: Vec<(TableRef, TableStats)>,
        home: &str,
    ) -> Model {
        let sname = |t: &TableRef| t.schema.clone().unwrap_or_else(|| home.to_owned());
        let mut schema_ix: HashMap<String, usize> = HashMap::new();
        let mut schemas: Vec<Schema> = Vec::new();
        let mut by_name: HashMap<(String, String), usize> = HashMap::new();
        let mut nodes = Vec::with_capacity(tables.len());
        for (t, _) in &tables {
            let s = sname(t);
            let si = *schema_ix.entry(s.clone()).or_insert_with(|| {
                schemas.push(Schema { name: s.clone(), hue: 0 });
                schemas.len() - 1
            });
            by_name.insert((s, t.name.clone()), nodes.len());
            nodes.push(Node {
                table: t.clone(),
                schema: si,
                name: t.name.clone(),
                view: t.kind == TableKind::View,
                cols: Vec::new(),
                indexes: Vec::new(),
                refs: Vec::new(),
                reads: Vec::new(),
                kids: Vec::new(),
                rows: None,
                bytes: None,
            });
        }
        for (i, (t, d)) in tables.into_iter().enumerate() {
            let own = sname(&t);
            let in_ix: HashSet<&str> = d.indexes.iter().flat_map(|x| x.columns.iter().map(String::as_str)).collect();
            let mut fk_of: HashMap<&str, usize> = HashMap::new();
            let mut refs = Vec::new();
            for k in &d.foreign_keys {
                let rs = k.ref_schema.clone().unwrap_or_else(|| own.clone());
                let Some(&to) = by_name.get(&(rs, k.ref_table.clone())) else { continue };
                for c in &k.columns {
                    fk_of.entry(c.as_str()).or_insert(to);
                }
                if let Some(c) = k.columns.first() {
                    refs.push(Ref { col: c.clone(), to, to_col: k.ref_columns.first().cloned() });
                }
            }
            let n = &mut nodes[i];
            n.cols = d
                .columns
                .iter()
                .map(|c| Col {
                    name: c.name.clone(),
                    ty: c.data_type.clone(),
                    pk: c.primary_key,
                    fk: fk_of.get(c.name.as_str()).copied(),
                    ix: in_ix.contains(c.name.as_str()),
                })
                .collect();
            n.indexes = d
                .indexes
                .iter()
                .map(|x| Ix {
                    name: x.name.clone(),
                    cols: x.columns.clone(),
                    kind: if x.primary {
                        IxKind::Primary
                    } else if x.unique {
                        IxKind::Unique
                    } else {
                        IxKind::Index
                    },
                })
                .collect();
            n.refs = refs;
        }
        for (v, t) in reads {
            let (Some(&vi), Some(&ti)) = (by_name.get(&(sname(&v), v.name.clone())), by_name.get(&(sname(&t), t.name.clone())))
            else {
                continue;
            };
            if vi != ti && !nodes[vi].reads.contains(&ti) {
                nodes[vi].reads.push(ti);
            }
        }
        for (t, s) in stats {
            if let Some(&i) = by_name.get(&(sname(&t), t.name.clone())) {
                nodes[i].rows = s.rows;
                nodes[i].bytes = match (s.data_bytes, s.index_bytes) {
                    (None, None) => None,
                    (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
                };
            }
        }
        let kids: Vec<(usize, usize)> =
            nodes.iter().enumerate().flat_map(|(i, n)| n.refs.iter().map(move |r| (r.to, i))).collect();
        for (to, from) in kids {
            if !nodes[to].kids.contains(&from) {
                nodes[to].kids.push(from);
            }
        }
        // Schemas with keys inside them first (most first), then the rest by
        // name: the tangled ones lead, plain lists of tables sit at the end.
        let mut inner = vec![0usize; schemas.len()];
        for n in &nodes {
            inner[n.schema] += n.refs.iter().filter(|r| nodes[r.to].schema == n.schema).count();
        }
        let mut order: Vec<usize> = (0..schemas.len()).collect();
        order.sort_by(|&a, &b| {
            (inner[b] > 0).cmp(&(inner[a] > 0)).then(inner[b].cmp(&inner[a])).then(schemas[a].name.cmp(&schemas[b].name))
        });
        let mut remap = vec![0; schemas.len()];
        for (new, &old) in order.iter().enumerate() {
            remap[old] = new;
        }
        let mut sorted: Vec<Schema> = order.iter().map(|&o| schemas[o].clone()).collect();
        for (i, s) in sorted.iter_mut().enumerate() {
            s.hue = HUES[i % HUES.len()];
        }
        for n in &mut nodes {
            n.schema = remap[n.schema];
        }
        Model { nodes, schemas: sorted }
    }

    pub(crate) fn tables(&self) -> usize {
        self.nodes.iter().filter(|n| !n.view).count()
    }

    pub(crate) fn find(&self, q: &str) -> Vec<usize> {
        let q = q.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let low: Vec<String> = self.nodes.iter().map(|n| n.name.to_lowercase()).collect();
        let mut out: Vec<usize> = (0..self.nodes.len()).filter(|&i| low[i].starts_with(&q)).collect();
        out.extend((0..self.nodes.len()).filter(|&i| !low[i].starts_with(&q) && low[i].contains(&q)));
        out.truncate(8);
        out
    }
}

// ---- options and edges --------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Opts {
    pub keys_only: bool,
    pub indexes: bool,
    pub views: bool,
    pub xlines: bool,
}

impl Default for Opts {
    fn default() -> Self {
        Opts { keys_only: false, indexes: true, views: true, xlines: true }
    }
}

/// f key in the schema, x key to another schema, v view reads (same
/// schema), xv view reads (other), s key to itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EK {
    F,
    X,
    V,
    XV,
    S,
}

impl EK {
    pub fn is_key(self) -> bool {
        matches!(self, EK::F | EK::X | EK::S)
    }
    pub fn cross(self) -> bool {
        matches!(self, EK::X | EK::XV)
    }
    pub fn view(self) -> bool {
        matches!(self, EK::V | EK::XV)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Edge {
    /// What is pointed at (or read).
    pub p: usize,
    /// What points (or reads).
    pub c: usize,
    pub pcol: Option<String>,
    pub ccol: Option<String>,
    pub k: EK,
}

/// All lines between one pair of schemas (a points at b).
#[derive(Clone, Debug)]
pub(crate) struct XlGroup {
    pub a: usize,
    pub b: usize,
    pub list: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Graph {
    pub edges: Vec<Edge>,
    pub edge_of: Vec<Vec<usize>>,
    pub xl: Vec<XlGroup>,
    pub shown: Vec<bool>,
}

pub(crate) fn shown(n: &Node, o: &Opts) -> bool {
    !n.view || o.views
}

impl Graph {
    pub(crate) fn build(m: &Model, o: &Opts) -> Graph {
        let shown: Vec<bool> = m.nodes.iter().map(|n| shown(n, o)).collect();
        let mut edges = Vec::new();
        for (i, n) in m.nodes.iter().enumerate() {
            if !shown[i] {
                continue;
            }
            for r in &n.refs {
                if !shown[r.to] {
                    continue;
                }
                let k = if r.to == i {
                    EK::S
                } else if m.nodes[r.to].schema == n.schema {
                    EK::F
                } else {
                    EK::X
                };
                edges.push(Edge { p: r.to, c: i, pcol: r.to_col.clone(), ccol: Some(r.col.clone()), k });
            }
            for &t in &n.reads {
                if shown[t] {
                    let k = if m.nodes[t].schema == n.schema { EK::V } else { EK::XV };
                    edges.push(Edge { p: t, c: i, pcol: None, ccol: None, k });
                }
            }
        }
        let mut xl: Vec<XlGroup> = Vec::new();
        let mut xl_ix: HashMap<(usize, usize), usize> = HashMap::new();
        let mut edge_of = vec![Vec::new(); m.nodes.len()];
        for (i, e) in edges.iter().enumerate() {
            if e.k.cross() {
                let key = (m.nodes[e.c].schema, m.nodes[e.p].schema);
                let gi = *xl_ix.entry(key).or_insert_with(|| {
                    xl.push(XlGroup { a: key.0, b: key.1, list: Vec::new() });
                    xl.len() - 1
                });
                xl[gi].list.push(i);
            }
            edge_of[e.p].push(i);
            if e.c != e.p {
                edge_of[e.c].push(i);
            }
        }
        Graph { edges, edge_of, xl, shown }
    }

    pub(crate) fn keys(&self) -> usize {
        self.edges.iter().filter(|e| e.k.is_key()).count()
    }

    /// Lines from this table to tables in other schemas.
    pub(crate) fn cross_count(&self, id: usize) -> usize {
        self.edge_of[id].iter().filter(|&&i| self.edges[i].k.cross()).count()
    }
}

// ---- sizes ------------------------------------------------------------

pub(crate) fn vis_cols<'a>(n: &'a Node, o: &Opts) -> Vec<&'a Col> {
    n.cols.iter().filter(|c| !o.keys_only || c.pk || c.fk.is_some()).collect()
}

pub(crate) fn card_h(n: &Node, o: &Opts) -> f32 {
    let mut h = HEAD + vis_cols(n, o).len() as f32 * ROW + PADB;
    if o.indexes && !n.indexes.is_empty() {
        h += 28. + n.indexes.len() as f32 * ROW;
    }
    h
}

fn size_in(n: &Node, o: &Opts, m: M) -> (f32, f32) {
    match m {
        M::Pill => (W, PH),
        M::Card => (W, card_h(n, o)),
    }
}

/// Where a line meets a table, from its top: the pill's middle, or the
/// column's row in a box.
pub(crate) fn row_off(n: &Node, o: &Opts, m: M, col: Option<&str>) -> f32 {
    if m == M::Pill {
        return PH / 2.;
    }
    if let Some(c) = col {
        if let Some(i) = vis_cols(n, o).iter().position(|x| x.name == c) {
            return HEAD + i as f32 * ROW + ROW / 2.;
        }
    }
    HEAD / 2.
}

// ---- layered layout ---------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Hop {
    pub x0: f32,
    pub y0: f32,
    pub lx: f32,
    pub x1: f32,
    pub y1: f32,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Lay {
    pub pos: Vec<Option<Pt>>,
    pub hops: HashMap<usize, Vec<Hop>>,
    pub moved: HashSet<usize>,
}

#[derive(Default)]
struct Sub {
    pos: Vec<(usize, Pt)>,
    hops: Vec<(usize, Vec<Hop>)>,
    w: f32,
    h: f32,
}

struct Vx {
    node: Option<usize>,
    w: f32,
    h: f32,
    l: usize,
}

struct HopT {
    u: usize,
    v: usize,
    l: usize,
    y0: f32,
    y1: f32,
    grp: (usize, String),
    k: Option<usize>,
    n: usize,
}

/// Parents (what is pointed at) on the left, children on the right. A line
/// that skips layers gets a slot in each layer it crosses, so it never runs
/// through a table. Lines leaving one key share a trunk in the gap; each gap
/// has lanes so the trunks do not lie on top of each other.
fn layout_graph(model: &Model, g: &Graph, o: &Opts, ids: &[usize], es_all: &[usize], m: M) -> Sub {
    let n_real = ids.len();
    let mut loc: HashMap<usize, usize> = HashMap::with_capacity(n_real);
    let mut vx: Vec<Vx> = Vec::with_capacity(n_real * 2);
    for (i, &id) in ids.iter().enumerate() {
        loc.insert(id, i);
        let (w, h) = size_in(&model.nodes[id], o, m);
        vx.push(Vx { node: Some(id), w, h, l: 0 });
    }
    let es: Vec<usize> = es_all
        .iter()
        .copied()
        .filter(|&e| {
            let e = &g.edges[e];
            e.p != e.c && loc.contains_key(&e.p) && loc.contains_key(&e.c)
        })
        .collect();
    let mut pre = vec![Vec::new(); n_real];
    let mut suc = vec![Vec::new(); n_real];
    for &e in &es {
        let (p, c) = (loc[&g.edges[e].p], loc[&g.edges[e].c]);
        suc[p].push(c);
        pre[c].push(p);
    }
    // Longest path from the sources; a cycle counts as a source.
    let mut lay: Vec<Option<usize>> = vec![None; n_real];
    let mut seen = vec![false; n_real];
    fn longest(v: usize, pre: &[Vec<usize>], lay: &mut [Option<usize>], seen: &mut [bool]) -> usize {
        if let Some(l) = lay[v] {
            return l;
        }
        if seen[v] {
            return 0;
        }
        seen[v] = true;
        let mut best = None;
        for &u in &pre[v] {
            let l = longest(u, pre, lay, seen);
            best = Some(best.map_or(l, |b: usize| b.max(l)));
        }
        let l = best.map_or(0, |b| b + 1);
        lay[v] = Some(l);
        l
    }
    for v in 0..n_real {
        longest(v, &pre, &mut lay, &mut seen);
    }
    let mut lay: Vec<usize> = lay.into_iter().map(|l| l.unwrap_or(0)).collect();
    // A table nothing points at from the left sits right next to what points at it.
    for v in 0..n_real {
        if pre[v].is_empty() && !suc[v].is_empty() {
            let mn = suc[v].iter().map(|&c| lay[c]).min().unwrap_or(0);
            lay[v] = mn.saturating_sub(1);
        }
    }
    let max_l = lay.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_l + 1];
    for v in 0..n_real {
        vx[v].l = lay[v];
        layers[lay[v]].push(v);
    }
    let mut chains: Vec<(usize, Vec<usize>)> = Vec::new();
    for &e in &es {
        let (p, c) = (loc[&g.edges[e].p], loc[&g.edges[e].c]);
        let (a, b) = (lay[p], lay[c]);
        if b <= a {
            continue;
        }
        let mut ch = vec![p];
        for l in a + 1..b {
            vx.push(Vx { node: None, w: 0., h: m.dummy_h(), l });
            let d = vx.len() - 1;
            layers[l].push(d);
            ch.push(d);
        }
        ch.push(c);
        chains.push((e, ch));
    }
    let nv = vx.len();
    let mut up = vec![Vec::new(); nv];
    let mut dn = vec![Vec::new(); nv];
    for (_, ch) in &chains {
        for w in ch.windows(2) {
            dn[w[0]].push(w[1]);
            up[w[1]].push(w[0]);
        }
    }
    // Order inside each layer: fewest crossings (barycentre sweeps).
    let name = |v: usize| vx[v].node.map(|id| model.nodes[id].name.as_str()).unwrap_or("");
    layers[0].sort_by(|&a, &b| dn[b].len().cmp(&dn[a].len()).then_with(|| name(a).cmp(name(b))));
    let mut idx = vec![0f32; nv];
    for ly in &layers {
        for (i, &v) in ly.iter().enumerate() {
            idx[v] = i as f32;
        }
    }
    let bary = |l: usize, nb: &[Vec<usize>], layers: &mut Vec<Vec<usize>>, idx: &mut Vec<f32>| {
        let ly = &mut layers[l];
        let key: HashMap<usize, f32> = ly
            .iter()
            .map(|&v| {
                let ns = &nb[v];
                let k = if ns.is_empty() { idx[v] } else { ns.iter().map(|&u| idx[u]).sum::<f32>() / ns.len() as f32 };
                (v, k)
            })
            .collect();
        ly.sort_by(|a, b| key[a].partial_cmp(&key[b]).unwrap_or(std::cmp::Ordering::Equal));
        for (i, &v) in ly.iter().enumerate() {
            idx[v] = i as f32;
        }
    };
    for l in 1..=max_l {
        bary(l, &up, &mut layers, &mut idx);
    }
    for _ in 0..6 {
        for l in (0..max_l).rev() {
            bary(l, &dn, &mut layers, &mut idx);
        }
        for l in 1..=max_l {
            bary(l, &up, &mut layers, &mut idx);
        }
    }
    // Heights: each table as level as it can be with what it joins.
    let gy = m.gy();
    let mut y = vec![0f32; nv];
    for ly in &layers {
        let mut c = 0.;
        for &v in ly {
            y[v] = c;
            c += vx[v].h + gy;
        }
    }
    let refy = |v: usize| -> f32 {
        if vx[v].node.is_none() {
            vx[v].h / 2.
        } else if m == M::Pill {
            PH / 2.
        } else {
            HEAD + ROW
        }
    };
    let place = |l: usize, nb: &dyn Fn(usize) -> Vec<usize>, y: &mut Vec<f32>| {
        let ly = &layers[l];
        if ly.is_empty() {
            return;
        }
        let want: Vec<f32> = ly
            .iter()
            .map(|&v| {
                let ns = nb(v);
                if ns.is_empty() {
                    y[v]
                } else {
                    ns.iter().map(|&u| y[u] + refy(u)).sum::<f32>() / ns.len() as f32 - refy(v)
                }
            })
            .collect();
        let mut f = vec![0f32; ly.len()];
        let mut b = vec![0f32; ly.len()];
        let mut pe = -1e9f32;
        for (i, &v) in ly.iter().enumerate() {
            f[i] = want[i].max(pe);
            pe = f[i] + vx[v].h + gy;
        }
        let mut ne = 1e9f32;
        for i in (0..ly.len()).rev() {
            let v = ly[i];
            b[i] = want[i].min(ne - vx[v].h - gy);
            ne = b[i];
        }
        for (i, &v) in ly.iter().enumerate() {
            y[v] = (f[i] + b[i]) / 2.;
        }
    };
    for it in 0..12 {
        if it % 2 == 0 {
            for l in 1..=max_l {
                place(l, &|v| up[v].clone(), &mut y);
            }
        } else {
            for l in (0..max_l).rev() {
                place(l, &|v| dn[v].clone(), &mut y);
            }
        }
    }
    for l in 0..=max_l {
        place(l, &|v| up[v].iter().chain(dn[v].iter()).copied().collect(), &mut y);
    }
    // The line pieces, gap by gap.
    let port_y = |v: usize, col: Option<&str>| -> f32 {
        match vx[v].node {
            None => y[v] + vx[v].h / 2.,
            Some(id) => y[v] + row_off(&model.nodes[id], o, m, col),
        }
    };
    let mut hops: Vec<HopT> = Vec::new();
    let mut hops_of: Vec<(usize, Vec<usize>)> = Vec::new();
    for (e, ch) in &chains {
        let ed = &g.edges[*e];
        let mut hs = Vec::new();
        for i in 0..ch.len() - 1 {
            let (u, v) = (ch[i], ch[i + 1]);
            let first = i == 0;
            let y0 = port_y(u, if first { ed.pcol.as_deref() } else { None });
            let y1 = port_y(v, if i == ch.len() - 2 { ed.ccol.as_deref() } else { None });
            let grp = if vx[u].node.is_none() {
                (u, String::new())
            } else {
                (u, format!("|{}", if first { ed.pcol.clone().unwrap_or_default() } else { String::new() }))
            };
            hops.push(HopT { u, v, l: vx[u].l, y0, y1, grp, k: None, n: 1 });
            hs.push(hops.len() - 1);
        }
        hops_of.push((*e, hs));
    }
    // Several lines into one table: spread their ends so the marks do not pile up.
    let mut ends: Vec<((usize, i32), Vec<usize>)> = Vec::new();
    let mut ends_ix: HashMap<(usize, i32), usize> = HashMap::new();
    for (_, hs) in &hops_of {
        let h = *hs.last().unwrap();
        if vx[hops[h].v].node.is_none() {
            continue;
        }
        let key = (hops[h].v, hops[h].y1.round() as i32);
        let gi = *ends_ix.entry(key).or_insert_with(|| {
            ends.push((key, Vec::new()));
            ends.len() - 1
        });
        ends[gi].1.push(h);
    }
    for (_, grp) in &mut ends {
        if grp.len() > 1 {
            grp.sort_by(|&a, &b| hops[a].y0.partial_cmp(&hops[b].y0).unwrap_or(std::cmp::Ordering::Equal));
            let room = if m == M::Pill { PH - 12. } else { HEAD - 12. };
            let span = room.min((grp.len() - 1) as f32 * 7.);
            let n = grp.len() as f32 - 1.;
            for (j, &h) in grp.iter().enumerate() {
                hops[h].y1 += -span / 2. + span * j as f32 / n;
            }
        }
    }
    // Lanes in each gap.
    let mut gap_w = vec![m.gx(); max_l];
    for l in 0..max_l {
        let mut groups: Vec<((usize, String), Vec<usize>)> = Vec::new();
        let mut gix: HashMap<(usize, String), usize> = HashMap::new();
        for (i, h) in hops.iter().enumerate() {
            if h.l != l {
                continue;
            }
            let gi = *gix.entry(h.grp.clone()).or_insert_with(|| {
                groups.push((h.grp.clone(), Vec::new()));
                groups.len() - 1
            });
            groups[gi].1.push(i);
        }
        let mut gs: Vec<(Vec<usize>, f32, f32)> = groups
            .into_iter()
            .map(|(_, mm)| {
                let a = mm.iter().flat_map(|&h| [hops[h].y0, hops[h].y1]).fold(f32::MAX, f32::min);
                let b = mm.iter().flat_map(|&h| [hops[h].y0, hops[h].y1]).fold(f32::MIN, f32::max);
                (mm, a, b)
            })
            .filter(|(_, a, b)| b - a >= 0.5)
            .collect();
        gs.sort_by(|p, q| {
            p.1.partial_cmp(&q.1).unwrap_or(std::cmp::Ordering::Equal).then(q.2.partial_cmp(&p.2).unwrap_or(std::cmp::Ordering::Equal))
        });
        let mut lane_end: Vec<f32> = Vec::new();
        let mut ks = Vec::with_capacity(gs.len());
        for (_, a, b) in &gs {
            let k = match lane_end.iter().position(|&e| e < a - 10.) {
                Some(k) => k,
                None => {
                    lane_end.push(0.);
                    lane_end.len() - 1
                }
            };
            lane_end[k] = *b;
            ks.push(k);
        }
        let n = lane_end.len().max(1);
        gap_w[l] = m.gx().max(56. + (n as f32 - 1.) * LANE);
        for ((mm, _, _), k) in gs.iter().zip(ks) {
            for &h in mm {
                hops[h].k = Some(k);
                hops[h].n = n;
            }
        }
    }
    let lw: Vec<f32> = layers.iter().map(|ly| ly.iter().map(|&v| vx[v].w).fold(0., f32::max)).collect();
    let mut lx = vec![0f32; max_l + 1];
    for l in 1..=max_l {
        lx[l] = lx[l - 1] + lw[l - 1] + gap_w[l - 1];
    }
    let (mut min_y, mut max_y) = (f32::MAX, f32::MIN);
    for v in 0..nv {
        min_y = min_y.min(y[v]);
        max_y = max_y.max(y[v] + vx[v].h);
    }
    let pos = ids.iter().enumerate().map(|(i, &id)| (id, pt(lx[vx[i].l], y[i] - min_y))).collect();
    let out_hops = hops_of
        .into_iter()
        .map(|(e, hs)| {
            let list = hs
                .into_iter()
                .map(|h| {
                    let h = &hops[h];
                    let g0 = lx[h.l] + lw[h.l];
                    let gw = gap_w[h.l];
                    let x0 = if vx[h.u].node.is_none() { g0 } else { lx[h.l] + W };
                    let x1 = lx[h.l + 1];
                    let lane = match h.k {
                        None => g0 + gw / 2.,
                        Some(k) => g0 + gw / 2. + (k as f32 - (h.n as f32 - 1.) / 2.) * LANE,
                    };
                    Hop { x0, y0: h.y0 - min_y, lx: lane, x1, y1: h.y1 - min_y }
                })
                .collect();
            (e, list)
        })
        .collect();
    Sub { pos, hops: out_hops, w: lx[max_l] + lw[max_l], h: max_y - min_y }
}

fn grid_layout(model: &Model, o: &Opts, ids: &[usize], m: M) -> Sub {
    if ids.is_empty() {
        return Sub::default();
    }
    let cols = 2usize.max(((ids.len() as f32 * 1.3).sqrt()).ceil() as usize);
    let (gx, gy) = (28., m.gy());
    let mut pos = Vec::new();
    let (mut y, mut w) = (0f32, 0f32);
    for row in ids.chunks(cols) {
        let (mut x, mut rh) = (0f32, 0f32);
        for &id in row {
            let (zw, zh) = size_in(&model.nodes[id], o, m);
            pos.push((id, pt(x, y)));
            x += zw + gx;
            rh = rh.max(zh);
        }
        w = w.max(x - gx);
        y += rh + gy;
    }
    Sub { pos, hops: Vec::new(), w, h: y - gy }
}

fn merge(d: &mut Lay, l: &Sub, ox: f32, oy: f32) {
    for &(id, p) in &l.pos {
        d.pos[id] = Some(pt(p.x + ox, p.y + oy));
    }
    for (e, hs) in &l.hops {
        d.hops.insert(
            *e,
            hs.iter().map(|h| Hop { x0: h.x0 + ox, y0: h.y0 + oy, lx: h.lx + ox, x1: h.x1 + ox, y1: h.y1 + oy }).collect(),
        );
    }
}

/// Items in rows no wider than `max_row`.
fn rows_of(sz: &[(f32, f32)], max_row: f32, gap: f32) -> Vec<Vec<usize>> {
    let mut rows = vec![Vec::new()];
    let mut x = 0.;
    for (i, z) in sz.iter().enumerate() {
        if x > 0. && x + z.0 > max_row {
            rows.push(Vec::new());
            x = 0.;
        }
        rows.last_mut().unwrap().push(i);
        x += z.0 + gap;
    }
    rows
}

fn place_rows(rows: &[Vec<usize>], sz: &[(f32, f32)], gap: f32) -> (Vec<Pt>, f32, f32) {
    let mut pos = vec![Pt::default(); sz.len()];
    let (mut y, mut w) = (0f32, 0f32);
    for r in rows {
        let (mut x, mut h) = (0f32, 0f32);
        for &i in r {
            pos[i] = pt(x, y);
            x += sz[i].0 + gap;
            h = h.max(sz[i].1);
        }
        w = w.max(x - gap);
        y += h + gap;
    }
    (pos, w, (y - gap).max(0.))
}

/// Where the user put tables by hand, per picture.
#[derive(Clone, Debug, Default)]
pub(crate) struct Moves {
    pub pill: HashMap<String, Pt>,
    pub card: HashMap<String, Pt>,
}

impl Moves {
    pub fn get(&self, m: M) -> &HashMap<String, Pt> {
        match m {
            M::Pill => &self.pill,
            M::Card => &self.card,
        }
    }
    pub fn get_mut(&mut self, m: M) -> &mut HashMap<String, Pt> {
        match m {
            M::Pill => &mut self.pill,
            M::Card => &mut self.card,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.pill.is_empty() && self.card.is_empty()
    }
}

/// A table's key for [`Moves`], stable across reads.
pub(crate) fn node_key(n: &Node) -> String {
    format!("{}.{}", n.table.schema.as_deref().unwrap_or(""), n.name)
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Scene {
    pub pill: Lay,
    pub card: Lay,
    /// Schemas per row of frames (main picture only).
    pub frows: Vec<Vec<usize>>,
}

impl Scene {
    pub fn lay(&self, m: M) -> &Lay {
        match m {
            M::Pill => &self.pill,
            M::Card => &self.card,
        }
    }
    pub fn lay_mut(&mut self, m: M) -> &mut Lay {
        match m {
            M::Pill => &mut self.pill,
            M::Card => &mut self.card,
        }
    }
}

fn empty_lay(n: usize) -> Lay {
    Lay { pos: vec![None; n], hops: HashMap::new(), moved: HashSet::new() }
}

/// The whole map: each schema a frame, frames in rows.
pub(crate) fn build_main(model: &Model, g: &Graph, o: &Opts, moves: &Moves) -> Scene {
    let n = model.nodes.len();
    let mut out = Scene { pill: empty_lay(n), card: empty_lay(n), frows: Vec::new() };
    let e_in: Vec<usize> = (0..g.edges.len()).filter(|&i| matches!(g.edges[i].k, EK::F | EK::V)).collect();
    struct Block {
        sc: usize,
        lay: [Vec<Sub>; 2],
        isl: [Sub; 2],
        inner: [(Vec<Pt>, f32, f32, f32); 2], // comp positions, iy, w, h
    }
    let mut blocks: Vec<Block> = Vec::new();
    for sc in 0..model.schemas.len() {
        let ns: Vec<usize> = (0..n).filter(|&i| g.shown[i] && model.nodes[i].schema == sc).collect();
        if ns.is_empty() {
            continue;
        }
        let set: HashSet<usize> = ns.iter().copied().collect();
        let es: Vec<usize> =
            e_in.iter().copied().filter(|&e| set.contains(&g.edges[e].p) && set.contains(&g.edges[e].c)).collect();
        let mut nb: HashMap<usize, Vec<usize>> = ns.iter().map(|&i| (i, Vec::new())).collect();
        for &e in &es {
            let (p, c) = (g.edges[e].p, g.edges[e].c);
            nb.get_mut(&p).unwrap().push(c);
            nb.get_mut(&c).unwrap().push(p);
        }
        let mut seen: HashSet<usize> = HashSet::new();
        let mut comps: Vec<Vec<usize>> = Vec::new();
        let mut isl: Vec<usize> = Vec::new();
        for &id in &ns {
            if !seen.insert(id) {
                continue;
            }
            if nb[&id].iter().all(|&w| w == id) {
                isl.push(id);
                continue;
            }
            let mut c = Vec::new();
            let mut st = vec![id];
            while let Some(v) = st.pop() {
                c.push(v);
                for &w in &nb[&v] {
                    if seen.insert(w) {
                        st.push(w);
                    }
                }
            }
            comps.push(c);
        }
        comps.sort_by(|a, b| b.len().cmp(&a.len()));
        isl.sort_by(|&a, &b| model.nodes[a].name.cmp(&model.nodes[b].name));
        let lay = [M::Pill, M::Card].map(|m| comps.iter().map(|c| layout_graph(model, g, o, c, &es, m)).collect::<Vec<_>>());
        let isl_l = [M::Pill, M::Card].map(|m| grid_layout(model, o, &isl, m));
        // Rows chosen on the pill map (the one you see whole), kept for the boxes.
        let cz: Vec<(f32, f32)> = lay[0].iter().map(|l| (l.w, l.h)).collect();
        let area: f32 = cz.iter().map(|z| z.0 * z.1).sum();
        let rows = rows_of(&cz, 900f32.max((area * 1.8).sqrt()), 56.);
        let inner = [0usize, 1].map(|mi| {
            let gap = if mi == 1 { 90. } else { 56. };
            let sz: Vec<(f32, f32)> = lay[mi].iter().map(|l| (l.w, l.h)).collect();
            let (pp, pw, ph) = place_rows(&rows, &sz, gap);
            let iy = if comps.is_empty() { 0. } else { ph + gap };
            let w = pw.max(isl_l[mi].w);
            (pp, iy, w, iy + isl_l[mi].h)
        });
        blocks.push(Block { sc, lay, isl: isl_l, inner });
    }
    const PAD: f32 = 44.;
    let sz = |mi: usize| -> Vec<(f32, f32)> {
        blocks.iter().map(|b| (b.inner[mi].2 + 2. * PAD, b.inner[mi].3 + 2. * PAD)).collect()
    };
    let cz = sz(0);
    let area: f32 = cz.iter().map(|z| z.0 * z.1).sum();
    let rows = rows_of(&cz, 1600f32.max((area * 3.4).sqrt()), 190.);
    out.frows = rows.iter().map(|r| r.iter().map(|&i| blocks[i].sc).collect()).collect();
    for (mi, m) in [M::Pill, M::Card].into_iter().enumerate() {
        let (pp, _, _) = place_rows(&rows, &sz(mi), if mi == 1 { 320. } else { 230. });
        let d = out.lay_mut(m);
        for (bi, b) in blocks.iter().enumerate() {
            let (ox, oy) = (pp[bi].x + PAD, pp[bi].y + PAD);
            for (ci, l) in b.lay[mi].iter().enumerate() {
                merge(d, l, ox + b.inner[mi].0[ci].x, oy + b.inner[mi].0[ci].y);
            }
            merge(d, &b.isl[mi], ox, oy + b.inner[mi].1);
        }
    }
    apply_moves(model, &mut out, moves);
    out
}

pub(crate) fn apply_moves(model: &Model, sc: &mut Scene, moves: &Moves) {
    if moves.is_empty() {
        return;
    }
    for (i, n) in model.nodes.iter().enumerate() {
        let key = node_key(n);
        for m in [M::Pill, M::Card] {
            if let Some(&p) = moves.get(m).get(&key) {
                let l = sc.lay_mut(m);
                if l.pos[i].is_some() {
                    l.pos[i] = Some(p);
                    l.moved.insert(i);
                }
            }
        }
    }
}

/// One table and its neighbours `depth` steps out, laid out alone; the
/// table stays where it is on screen.
pub(crate) fn build_focus(model: &Model, g: &Graph, o: &Opts, center: usize, depth: usize, at: Pt) -> Scene {
    let mut nbr: HashMap<usize, Vec<usize>> = HashMap::new();
    for e in &g.edges {
        if e.k == EK::S {
            continue;
        }
        nbr.entry(e.p).or_default().push(e.c);
        nbr.entry(e.c).or_default().push(e.p);
    }
    let mut set: HashSet<usize> = HashSet::from([center]);
    let mut ids = vec![center];
    let mut fr = vec![center];
    for _ in 0..depth {
        let mut nx = Vec::new();
        for v in fr {
            for &w in nbr.get(&v).map(Vec::as_slice).unwrap_or(&[]) {
                if set.insert(w) {
                    ids.push(w);
                    nx.push(w);
                }
            }
        }
        fr = nx;
    }
    let es: Vec<usize> = (0..g.edges.len())
        .filter(|&i| {
            let e = &g.edges[i];
            e.k != EK::S && set.contains(&e.p) && set.contains(&e.c)
        })
        .collect();
    let n = model.nodes.len();
    let mut out = Scene { pill: empty_lay(n), card: empty_lay(n), frows: Vec::new() };
    for m in [M::Pill, M::Card] {
        let l = layout_graph(model, g, o, &ids, &es, m);
        let lp = l.pos.iter().find(|(id, _)| *id == center).map(|(_, p)| *p).unwrap_or_default();
        merge(out.lay_mut(m), &l, at.x - lp.x, at.y - lp.y);
    }
    out
}

// ---- lines between schemas --------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct XLine {
    pub group: usize,
    pub pts: Vec<Pt>,
    /// The child schema's end (forked) and the parent's (bar): point and
    /// which way the frame edge faces (-1 up, 1 down).
    pub end_a: (Pt, f32),
    pub end_b: (Pt, f32),
    pub keys: usize,
    pub views: usize,
    /// Middle of the longest flat piece, for the label.
    pub label: Pt,
}

/// One line per pair of schemas. It leaves the frame at the bottom (or
/// top), runs along the empty street between rows of frames, and if it must
/// pass other rows it goes down a gap that is free in all of them. Each
/// street has lanes.
pub(crate) fn route_xl(g: &Graph, frows: &[Vec<usize>], frames: &[Option<Rect>], s: f32, t: f32) -> Vec<XLine> {
    struct Band {
        top: f32,
        bot: f32,
        iv: Vec<(f32, f32)>,
    }
    let mut row_of: HashMap<usize, usize> = HashMap::new();
    let bands: Vec<Band> = frows
        .iter()
        .enumerate()
        .map(|(i, r)| {
            for &n in r {
                row_of.insert(n, i);
            }
            let rs: Vec<Rect> = r.iter().filter_map(|&n| frames.get(n).copied().flatten()).collect();
            if rs.is_empty() {
                Band { top: 0., bot: 0., iv: Vec::new() }
            } else {
                Band {
                    top: rs.iter().map(|q| q.y).fold(f32::MAX, f32::min),
                    bot: rs.iter().map(|q| q.y + q.h).fold(f32::MIN, f32::max),
                    iv: rs.iter().map(|q| (q.x, q.x + q.w)).collect(),
                }
            }
        })
        .collect();
    let nr = bands.len();
    let lab_h = (30. / s).min(70.);
    let sp = if t < 0.5 { 16. } else { 20. };
    let gap = 18.;
    struct Link {
        group: usize,
        side_a: bool, // true: top
        side_b: bool,
        st_a: usize,
        st_b: usize,
        xa: f32,
        ea: f32,
        xb: f32,
        eb: f32,
        x: Option<f32>,
        ya: f32,
        yb: f32,
    }
    let fr = |i: usize| frames.get(i).copied().flatten();
    let mut links: Vec<Link> = g
        .xl
        .iter()
        .enumerate()
        .filter(|(_, l)| fr(l.a).is_some() && fr(l.b).is_some() && row_of.contains_key(&l.a) && row_of.contains_key(&l.b))
        .map(|(gi, l)| {
            let (ia, ib) = (row_of[&l.a], row_of[&l.b]);
            let (down, up) = (ib > ia, ib < ia);
            Link {
                group: gi,
                side_a: up,
                side_b: down,
                st_a: if up { ia } else { ia + 1 },
                st_b: if down { ib } else if up { ib + 1 } else { ia + 1 },
                xa: 0.,
                ea: 0.,
                xb: 0.,
                eb: 0.,
                x: None,
                ya: 0.,
                yb: 0.,
            }
        })
        .collect();
    // Where each line meets its frame: spread along the edge, ordered by where it goes.
    let mut ends: Vec<((usize, bool), Vec<(usize, bool)>)> = Vec::new();
    let mut eix: HashMap<(usize, bool), usize> = HashMap::new();
    for (li, k) in links.iter().enumerate() {
        let l = &g.xl[k.group];
        for (key, end_a) in [((l.a, k.side_a), true), ((l.b, k.side_b), false)] {
            let gi = *eix.entry(key).or_insert_with(|| {
                ends.push((key, Vec::new()));
                ends.len() - 1
            });
            ends[gi].1.push((li, end_a));
        }
    }
    for ((name, top), mut list) in ends {
        let r = fr(name).unwrap();
        let far = |&(li, end_a): &(usize, bool)| {
            let l = &g.xl[links[li].group];
            let o = fr(if end_a { l.b } else { l.a }).unwrap();
            o.x + o.w / 2.
        };
        list.sort_by(|p, q| far(p).partial_cmp(&far(q)).unwrap_or(std::cmp::Ordering::Equal));
        let x0 = if top { r.x + r.w * 0.45 } else { r.x + 40. };
        let x1 = r.x + r.w - 40.;
        let n = list.len();
        for (j, &(li, end_a)) in list.iter().enumerate() {
            let x = if n == 1 {
                if top { (x0 + x1) / 2. } else { r.x + r.w / 2. }
            } else {
                x0 + (x1 - x0) * j as f32 / (n - 1) as f32
            };
            let e = if top { r.y } else { r.y + r.h };
            if end_a {
                links[li].xa = x;
                links[li].ea = e;
            } else {
                links[li].xb = x;
                links[li].eb = e;
            }
        }
    }
    // A gap free in every row the line has to pass.
    let mut used_x: HashMap<i32, i32> = HashMap::new();
    for k in links.iter_mut() {
        if k.st_a == k.st_b {
            continue;
        }
        let (lo, hi) = (k.st_a.min(k.st_b), k.st_a.max(k.st_b));
        let mut free = vec![(-1e9f32, 1e9f32)];
        for band in bands.iter().take(hi).skip(lo) {
            let mut iv = band.iv.clone();
            iv.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            let mut nx = Vec::new();
            for &(l, h) in &free {
                let mut cur = l;
                for &(a, b) in &iv {
                    if b + 40. <= cur || a - 40. >= h {
                        continue;
                    }
                    if a - 40. > cur {
                        nx.push((cur, a - 40.));
                    }
                    cur = cur.max(b + 40.);
                }
                if cur < h {
                    nx.push((cur, h));
                }
            }
            free = nx;
        }
        let mid = (k.xa + k.xb) / 2.;
        let mut best = (mid, -1e9f32, 1e9f32);
        let mut bd = f32::MAX;
        for &(l, h) in &free {
            let c = mid.clamp(l, h.max(l));
            if (c - mid).abs() < bd {
                bd = (c - mid).abs();
                best = (c, l, h);
            }
        }
        let key = (best.0 / 60.).round() as i32;
        let n = used_x.entry(key).or_insert(-1);
        *n += 1;
        let dir = if best.0 >= best.2 - 1. { -1. } else { 1. };
        k.x = Some((best.0 + dir * *n as f32 * sp).clamp(best.1, best.2.max(best.1)));
    }
    // Lanes in each street.
    let mut segs: HashMap<usize, Vec<(usize, bool, f32, f32)>> = HashMap::new();
    for (li, k) in links.iter().enumerate() {
        let a = k.x.unwrap_or(k.xb);
        segs.entry(k.st_a).or_default().push((li, true, k.xa.min(a), k.xa.max(a)));
        if let Some(x) = k.x {
            segs.entry(k.st_b).or_default().push((li, false, x.min(k.xb), x.max(k.xb)));
        }
    }
    for (st, mut list) in segs {
        list.sort_by(|p, q| p.2.partial_cmp(&q.2).unwrap_or(std::cmp::Ordering::Equal));
        let mut lane: Vec<f32> = Vec::new();
        for (li, which_a, a, b) in list {
            let n = match lane.iter().position(|&e| e < a - 24.) {
                Some(n) => n,
                None => {
                    lane.push(0.);
                    lane.len() - 1
                }
            };
            lane[n] = b;
            let off = n as f32 * sp;
            let y = if st == 0 {
                bands[0].top - lab_h - gap - off
            } else if st >= nr {
                bands[nr - 1].bot + gap + off
            } else {
                bands[st - 1].bot + gap + off
            };
            if which_a {
                links[li].ya = y;
            } else {
                links[li].yb = y;
            }
        }
    }
    links
        .iter()
        .map(|k| {
            let pts = match k.x {
                None => vec![pt(k.xa, k.ea), pt(k.xa, k.ya), pt(k.xb, k.ya), pt(k.xb, k.eb)],
                Some(x) => vec![pt(k.xa, k.ea), pt(k.xa, k.ya), pt(x, k.ya), pt(x, k.yb), pt(k.xb, k.yb), pt(k.xb, k.eb)],
            };
            let list = &g.xl[k.group].list;
            let keys = list.iter().filter(|&&e| g.edges[e].k.is_key()).count();
            let (mut li, mut best) = (1usize, -1f32);
            for i in 0..pts.len() - 1 {
                let l = (pts[i + 1].x - pts[i].x).abs();
                if pts[i].y == pts[i + 1].y && l > best {
                    best = l;
                    li = i;
                }
            }
            XLine {
                group: k.group,
                end_a: (pt(k.xa, k.ea), if k.side_a { -1. } else { 1. }),
                end_b: (pt(k.xb, k.eb), if k.side_b { -1. } else { 1. }),
                label: pt((pts[li].x + pts[li + 1].x) / 2., pts[li].y),
                pts,
                keys,
                views: list.len() - keys,
            }
        })
        .collect()
}

/// Where the list of a table's links to other schemas goes: left, then
/// top, bottom, right, each a little further out until no table is under
/// it. `others` are the other tables' rects; sizes are in world units.
pub(crate) fn place_card(node: Rect, cw: f32, ch: f32, k: f32, others: &[Rect]) -> (Pt, Pt, Pt) {
    let (l, m) = (26. * k, 6. * k);
    let (cx, cy) = (node.x + node.w / 2., node.y + node.h / 2.);
    let mut best = None;
    let mut bh = f32::MAX;
    'out: for n in 0..10 {
        let d = l + n as f32 * 30. * k;
        for (p, a, b) in [
            (pt(node.x - d - cw, cy - ch / 2.), pt(node.x, cy), pt(node.x - d, cy)),
            (pt(cx - cw / 2., node.y - d - ch), pt(cx, node.y), pt(cx, node.y - d)),
            (pt(cx - cw / 2., node.y + node.h + d), pt(cx, node.y + node.h), pt(cx, node.y + node.h + d)),
            (pt(node.x + node.w + d, cy - ch / 2.), pt(node.x + node.w, cy), pt(node.x + node.w + d, cy)),
        ] {
            let hit: f32 = others
                .iter()
                .map(|r| {
                    let w = (r.x + r.w).min(p.x + cw + m) - r.x.max(p.x - m);
                    let h = (r.y + r.h).min(p.y + ch + m) - r.y.max(p.y - m);
                    if w > 0. && h > 0. { w * h } else { 0. }
                })
                .sum();
            if hit < bh {
                bh = hit;
                best = Some((p, a, b));
            }
            if hit == 0. {
                break 'out;
            }
        }
    }
    best.unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use olv_drivers::{ColumnInfo, ForeignKey, IndexInfo};

    fn t(s: &str, n: &str) -> TableRef {
        TableRef { schema: Some(s.into()), name: n.into(), kind: TableKind::Table }
    }

    fn table(cols: &[&str], fks: &[(&str, &str, &str)]) -> TableDetail {
        TableDetail {
            columns: cols
                .iter()
                .enumerate()
                .map(|(i, c)| ColumnInfo {
                    name: (*c).into(),
                    data_type: "bigint".into(),
                    nullable: i > 0,
                    default: None,
                    primary_key: i == 0,
                    comment: None,
                    extra: None,
                })
                .collect(),
            indexes: vec![IndexInfo { name: "pk".into(), columns: vec![cols[0].into()], unique: true, primary: true }],
            foreign_keys: fks
                .iter()
                .map(|(c, s, tb)| ForeignKey {
                    name: format!("{c}_fk"),
                    columns: vec![(*c).into()],
                    ref_schema: Some((*s).into()),
                    ref_table: (*tb).into(),
                    ref_columns: vec!["id".into()],
                })
                .collect(),
            ..Default::default()
        }
    }

    fn shop() -> Model {
        Model::build(
            vec![
                (t("sales", "customers"), table(&["id", "email"], &[])),
                (t("sales", "orders"), table(&["id", "customer_id"], &[("customer_id", "sales", "customers")])),
                (
                    t("sales", "order_items"),
                    table(&["id", "order_id", "variant_id"], &[("order_id", "sales", "orders"), ("variant_id", "catalog", "variants")]),
                ),
                (t("catalog", "variants"), table(&["id", "product_id"], &[("product_id", "catalog", "products")])),
                (t("catalog", "products"), table(&["id"], &[])),
                (t("audit", "log"), table(&["id"], &[])),
            ],
            vec![],
            vec![],
            "public",
        )
    }

    #[test]
    fn model_links_keys_and_orders_schemas() {
        let m = shop();
        let names: Vec<_> = m.schemas.iter().map(|s| s.name.as_str()).collect();
        // Most keys inside first; a schema with none goes last.
        assert_eq!(names, ["sales", "catalog", "audit"]);
        let items = m.nodes.iter().find(|n| n.name == "order_items").unwrap();
        assert_eq!(items.refs.len(), 2);
        assert!(items.cols[1].fk.is_some() && items.cols[0].pk && items.cols[0].ix);
        let g = Graph::build(&m, &Opts::default());
        assert_eq!(g.keys(), 4);
        assert_eq!(g.xl.len(), 1);
        assert_eq!(g.edges.iter().filter(|e| e.k == EK::X).count(), 1);
    }

    #[test]
    fn parents_sit_left_of_children_and_nothing_overlaps() {
        let m = shop();
        let o = Opts::default();
        let g = Graph::build(&m, &o);
        let sc = build_main(&m, &g, &o, &Moves::default());
        for mm in [M::Pill, M::Card] {
            let l = sc.lay(mm);
            let at = |n: &str| l.pos[m.nodes.iter().position(|x| x.name == n).unwrap()].unwrap();
            assert!(at("customers").x < at("orders").x);
            assert!(at("orders").x < at("order_items").x);
            let rects: Vec<Rect> = m
                .nodes
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let p = l.pos[i].unwrap();
                    Rect { x: p.x, y: p.y, w: W, h: size_in(n, &o, mm).1 }
                })
                .collect();
            for (i, a) in rects.iter().enumerate() {
                for b in &rects[i + 1..] {
                    let apart = a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y;
                    assert!(apart, "{a:?} {b:?} in {mm:?}");
                }
            }
            // Every key inside a schema has square line pieces.
            for (i, e) in g.edges.iter().enumerate() {
                if e.k == EK::F {
                    assert!(!l.hops[&i].is_empty());
                }
            }
        }
        assert_eq!(sc.frows.concat().len(), 3);
    }

    #[test]
    fn a_cycle_still_lays_out() {
        let m = Model::build(
            vec![
                (t("s", "a"), table(&["id", "b_id"], &[("b_id", "s", "b")])),
                (t("s", "b"), table(&["id", "a_id"], &[("a_id", "s", "a")])),
                (t("s", "c"), table(&["id", "parent_id"], &[("parent_id", "s", "c")])),
            ],
            vec![],
            vec![],
            "public",
        );
        let o = Opts::default();
        let g = Graph::build(&m, &o);
        assert!(g.edges.iter().any(|e| e.k == EK::S));
        let sc = build_main(&m, &g, &o, &Moves::default());
        assert!(sc.pill.pos.iter().all(Option::is_some));
    }

    #[test]
    fn moved_tables_stay_where_they_were_put() {
        let m = shop();
        let o = Opts::default();
        let g = Graph::build(&m, &o);
        let mut mv = Moves::default();
        mv.pill.insert("sales.orders".into(), pt(-500., -500.));
        let sc = build_main(&m, &g, &o, &mv);
        let i = m.nodes.iter().position(|n| n.name == "orders").unwrap();
        assert_eq!(sc.pill.pos[i], Some(pt(-500., -500.)));
        assert!(sc.pill.moved.contains(&i));
        assert!(!sc.card.moved.contains(&i));
    }

    #[test]
    fn focus_keeps_the_center_in_place() {
        let m = shop();
        let o = Opts::default();
        let g = Graph::build(&m, &o);
        let c = m.nodes.iter().position(|n| n.name == "orders").unwrap();
        let sc = build_focus(&m, &g, &o, c, 1, pt(100., 200.));
        assert_eq!(sc.pill.pos[c], Some(pt(100., 200.)));
        // orders + customers + order_items
        assert_eq!(sc.pill.pos.iter().filter(|p| p.is_some()).count(), 3);
    }

    #[test]
    fn schema_lines_run_in_the_streets() {
        let m = shop();
        let o = Opts::default();
        let g = Graph::build(&m, &o);
        let frames = vec![
            Some(Rect { x: 0., y: 0., w: 600., h: 300. }),
            Some(Rect { x: 0., y: 600., w: 400., h: 200. }),
            Some(Rect { x: 500., y: 600., w: 400., h: 200. }),
        ];
        let frows = vec![vec![0], vec![1, 2]];
        let xl = route_xl(&g, &frows, &frames, 0.3, 0.);
        assert_eq!(xl.len(), 1);
        let l = &xl[0];
        assert_eq!(l.keys, 1);
        // sales (row 0) points at catalog (row 1): out of the bottom, into the top.
        assert_eq!(l.end_a.0.y, 300.);
        assert_eq!(l.end_b.0.y, 600.);
        assert!(l.pts.iter().skip(1).take(l.pts.len() - 2).all(|p| p.y > 300. && p.y < 600.));
    }

    #[test]
    fn the_link_card_goes_where_no_table_is() {
        let node = Rect { x: 0., y: 0., w: W, h: PH };
        let left = Rect { x: -400., y: -100., w: 380., h: 300. };
        let (p, _, _) = place_card(node, 230., 120., 1., &[left]);
        // Left is taken: the card goes above.
        assert!(p.y + 120. <= 0.);
    }

    #[test]
    fn find_prefers_names_that_start_with_it() {
        let m = shop();
        let hits: Vec<_> = m.find("or").into_iter().map(|i| m.nodes[i].name.as_str()).collect();
        assert_eq!(hits, ["orders", "order_items"]);
        assert!(m.find("  ").is_empty());
    }
}
