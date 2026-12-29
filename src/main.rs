use eframe::{
    App, Frame, NativeOptions,
    egui::{
        Align2, Area, Color32, Context, FontId, Frame as Panel, Id, Pos2, Rect, Response,
        ScrollArea, Shape, Stroke, StrokeKind, Ui, vec2,
    },
    run_native,
};
use gtfs_structures::{Gtfs, GtfsReader};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    error::Error,
    fs,
    path::Path,
    sync::mpsc::Receiver,
    time::Duration,
};
use walkers::{HttpTiles, Map, MapMemory, Plugin, Projector, lon_lat, sources::OpenStreetMap};

const GTFS_URL: &str = "https://www.gtt.to.it/open_data/gtt_gtfs.zip";
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

// how close (in meters) two lines must be to count as the same street,
// from the most detailed level to the least
const NODE_SPACING: f64 = 10.0;
// lines only merge if they run within about 30 degrees of each other
const SAME_DIRECTION: f64 = 0.86;
const SNAP_METERS: [f64; 3] = [55.0, 70.0, 130.0];

#[derive(Serialize, Deserialize)]
struct MapData {
    routes: Vec<RouteData>,
    stops: Vec<StopData>,
}

#[derive(Serialize, Deserialize)]
struct RouteData {
    name: String,
    long_name: String,
    kind: String,
    extraurban: bool,
    lines: Vec<Vec<(f64, f64)>>, // (lon, lat)
}

#[derive(Serialize, Deserialize)]
struct StopData {
    id: String,
    name: String,
    pos: (f64, f64), // (lon, lat)
    routes: Vec<String>,
    extraurban: bool, // served only by extraurban routes
}

fn build_map_data(gtfs: &Gtfs) -> MapData {
    let mut shape_ids: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut stop_routes: HashMap<&str, BTreeSet<&str>> = HashMap::new();

    for trip in gtfs.trips.values() {
        let Some(route) = gtfs.routes.get(&trip.route_id) else {
            continue;
        };

        if let Some(shape_id) = &trip.shape_id {
            shape_ids.entry(&route.id).or_default().insert(shape_id);
        }

        if let Some(name) = &route.short_name {
            for stop_time in &trip.stop_times {
                stop_routes
                    .entry(&stop_time.stop.id)
                    .or_default()
                    .insert(name);
            }
        }
    }

    let extraurban_agencies: HashSet<Option<&str>> = gtfs
        .agencies
        .iter()
        .filter(|a| a.name.to_lowercase().contains("extraurban"))
        .map(|a| a.id.as_deref())
        .collect();
    let is_extraurban =
        |route: &gtfs_structures::Route| extraurban_agencies.contains(&route.agency_id.as_deref());

    let urban_names: HashSet<&str> = gtfs
        .routes
        .values()
        .filter(|r| !is_extraurban(r))
        .filter_map(|r| r.short_name.as_deref())
        .collect();

    let mut sorted: Vec<_> = gtfs.routes.values().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let routes = sorted
        .into_iter()
        .map(|route| {
            let lines = shape_ids
                .get(route.id.as_str())
                .into_iter()
                .flatten()
                .filter_map(|id| gtfs.shapes.get(*id))
                .map(|points| points.iter().map(|p| (p.longitude, p.latitude)).collect())
                .collect();

            RouteData {
                name: route.short_name.clone().unwrap_or_default(),
                long_name: route.long_name.clone().unwrap_or_default(),
                kind: format!("{:?}", route.route_type),
                extraurban: is_extraurban(route),
                lines,
            }
        })
        .collect();

    let stops = gtfs
        .stops
        .values()
        .filter_map(|stop| {
            let routes = stop_routes.get(stop.id.as_str())?;

            Some(StopData {
                id: stop.id.clone(),
                name: stop.name.clone().unwrap_or_default(),
                pos: (stop.longitude?, stop.latitude?),
                routes: routes.iter().map(|r| r.to_string()).collect(),
                extraurban: !routes.iter().any(|r| urban_names.contains(r)),
            })
        })
        .collect();

    MapData { routes, stops }
}

fn is_fresh(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < MAX_AGE)
}

fn load_map_data() -> Result<MapData, Box<dyn Error>> {
    let dir = dirs::cache_dir().ok_or("no cache dir")?.join("fermata");
    fs::create_dir_all(&dir)?;
    let cache = dir.join("mapdata-v3.bin");

    // fast path: already processed
    if is_fresh(&cache)
        && let Ok(data) = postcard::from_bytes(&fs::read(&cache)?)
    {
        return Ok(data);
    }

    // slow path: download, parse, save
    let zip = dir.join("gtfs.zip");
    let response = ureq::get(GTFS_URL).call()?;
    let mut file = fs::File::create(&zip)?;
    std::io::copy(&mut response.into_body().into_reader(), &mut file)?;

    let gtfs = GtfsReader::default().read_from_path(&zip)?;
    let data = build_map_data(&gtfs);
    fs::write(&cache, postcard::to_stdvec(&data)?)?;

    Ok(data)
}

type Point = (f64, f64); // (lon, lat)

/// A stretch of street used by the same set of routes.
struct Stretch {
    routes: Vec<usize>,
    points: Vec<Point>,
    min: Point,
    max: Point,
}

struct Loaded {
    data: MapData,
    // [urban only, everything], each with one network per detail level
    networks: [[Vec<Stretch>; 3]; 2],
}

impl Loaded {
    fn new(data: MapData) -> Self {
        let networks = [false, true].map(|extraurban| {
            SNAP_METERS.map(|snap| build_network(&data.routes, extraurban, snap))
        });

        Self { data, networks }
    }
}

fn to_meters((lon, lat): Point) -> Point {
    // good enough around Turin
    (lon * 78_630.0, lat * 111_130.0)
}

/// Merges all route lines, so that a shared street exists only once.
fn build_network(routes: &[RouteData], extraurban: bool, snap: f64) -> Vec<Stretch> {
    let mut nodes: Vec<Point> = Vec::new();
    let mut headings: Vec<Point> = Vec::new(); // direction of the street at each node
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut edges: BTreeMap<(usize, usize), BTreeSet<usize>> = BTreeMap::new();

    for (route_index, route) in routes.iter().enumerate() {
        if route.extraurban && !extraurban {
            continue;
        }

        for line in &route.lines {
            let mut previous: Option<usize> = None;
            // added to the grid after the line, so a line keeps all its own
            // points and others have a dense path to snap onto
            let mut fresh = Vec::new();

            // add points in between, so long straight parts can snap too
            for pair in line.windows(2) {
                let (a, b) = (to_meters(pair[0]), to_meters(pair[1]));
                let length = (b.0 - a.0).hypot(b.1 - a.1);
                let steps = (length / NODE_SPACING.max(snap / 6.0)).ceil().max(1.0) as usize;

                if length == 0.0 {
                    continue;
                }
                let heading = ((b.0 - a.0) / length, (b.1 - a.1) / length);

                for step in 0..=steps {
                    let t = step as f64 / steps as f64;
                    let point = (
                        pair[0].0 + (pair[1].0 - pair[0].0) * t,
                        pair[0].1 + (pair[1].1 - pair[0].1) * t,
                    );
                    let (x, y) = to_meters(point);
                    let cell = ((x / snap).floor() as i64, (y / snap).floor() as i64);

                    // reuse the closest node within reach, else make one
                    let mut best: Option<(usize, f64)> = None;
                    for dx in -1..=1 {
                        for dy in -1..=1 {
                            for &n in grid.get(&(cell.0 + dx, cell.1 + dy)).into_iter().flatten() {
                                let (nx, ny) = to_meters(nodes[n]);
                                let d = (nx - x).hypot(ny - y);
                                // either way along the street counts
                                let aligned =
                                    (headings[n].0 * heading.0 + headings[n].1 * heading.1).abs()
                                        > SAME_DIRECTION;
                                if aligned && d <= snap && best.is_none_or(|(_, bd)| d < bd) {
                                    best = Some((n, d));
                                }
                            }
                        }
                    }

                    let node = match best {
                        Some((n, _)) => n,
                        None => {
                            nodes.push(point);
                            headings.push(heading);
                            fresh.push((cell, nodes.len() - 1));
                            nodes.len() - 1
                        }
                    };

                    if let Some(p) = previous
                        && p != node
                    {
                        edges
                            .entry((p.min(node), p.max(node)))
                            .or_default()
                            .insert(route_index);
                    }
                    previous = Some(node);
                }
            }

            for (cell, node) in fresh {
                grid.entry(cell).or_default().push(node);
            }
        }
    }

    remove_shortcuts(&nodes, &mut edges, snap);
    smooth(&mut nodes, &edges);
    join_edges(&nodes, edges)
}

/// An edge that skips over some nodes is the same street as the path through
/// them, so move its routes there and drop it.
fn remove_shortcuts(
    nodes: &[Point],
    edges: &mut BTreeMap<(usize, usize), BTreeSet<usize>>,
    snap: f64,
) {
    let key = |a: usize, b: usize| (a.min(b), a.max(b));
    // in centimeters, so distances can be ordered
    let length = |a: usize, b: usize| {
        let (a, b) = (to_meters(nodes[a]), to_meters(nodes[b]));
        ((b.0 - a.0).hypot(b.1 - a.1) * 100.0) as u64
    };

    let mut neighbours = vec![BTreeSet::new(); nodes.len()];
    for &(a, b) in edges.keys() {
        neighbours[a].insert(b);
        neighbours[b].insert(a);
    }

    let mut longest_first: Vec<_> = edges.keys().copied().collect();
    longest_first.sort_by_key(|&(a, b)| std::cmp::Reverse(length(a, b)));

    for (from, to) in longest_first {
        // only allow a small detour
        let limit = length(from, to) + (snap * 50.0) as u64;

        // shortest other way from one end to the other
        let mut queue = BTreeSet::from([(0, from)]);
        let mut best = HashMap::from([(from, (0, from))]);

        while let Some((distance, node)) = queue.pop_first() {
            if node == to {
                break;
            }
            for &next in &neighbours[node] {
                if (node, next) == (from, to) {
                    continue;
                }
                let total = distance + length(node, next);
                if total <= limit && best.get(&next).is_none_or(|&(d, _)| total < d) {
                    best.insert(next, (total, node));
                    queue.insert((total, next));
                }
            }
        }

        if !best.contains_key(&to) {
            continue;
        }
        let Some(routes) = edges.remove(&key(from, to)) else {
            continue;
        };
        neighbours[from].remove(&to);
        neighbours[to].remove(&from);

        let mut node = to;
        while node != from {
            let before = best[&node].1;
            edges
                .entry(key(before, node))
                .or_default()
                .extend(routes.iter().copied());
            node = before;
        }
    }
}

/// Pulls each node towards its neighbours, to take the wobble out of streets.
fn smooth(nodes: &mut [Point], edges: &BTreeMap<(usize, usize), BTreeSet<usize>>) {
    let mut neighbours = vec![Vec::new(); nodes.len()];
    for &(a, b) in edges.keys() {
        neighbours[a].push(b);
        neighbours[b].push(a);
    }

    for _ in 0..3 {
        let old = nodes.to_vec();
        for (i, near) in neighbours.iter().enumerate() {
            // ends and junctions stay where they are
            if let [a, b] = near[..] {
                nodes[i] = (
                    (old[a].0 + 2.0 * old[i].0 + old[b].0) / 4.0,
                    (old[a].1 + 2.0 * old[i].1 + old[b].1) / 4.0,
                );
            }
        }
    }
}

/// Joins neighbouring edges with the same routes into longer stretches.
fn join_edges(nodes: &[Point], edges: BTreeMap<(usize, usize), BTreeSet<usize>>) -> Vec<Stretch> {
    let mut groups: BTreeMap<Vec<usize>, Vec<(usize, usize)>> = BTreeMap::new();
    for (edge, routes) in edges {
        groups
            .entry(routes.into_iter().collect())
            .or_default()
            .push(edge);
    }

    let mut stretches = Vec::new();

    for (routes, group) in groups {
        let mut neighbours: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(a, b) in &group {
            neighbours.entry(a).or_default().push(b);
            neighbours.entry(b).or_default().push(a);
        }

        let mut used = HashSet::new();
        // start from ends and junctions first, then whatever loops remain
        let mut starts: Vec<usize> = neighbours.keys().copied().collect();
        starts.sort_by_key(|n| neighbours[n].len() == 2);

        for start in starts {
            loop {
                let mut current = start;
                let mut path = vec![current];

                while let Some(&next) = neighbours[&current]
                    .iter()
                    .find(|&&n| !used.contains(&(current.min(n), current.max(n))))
                {
                    used.insert((current.min(next), current.max(next)));
                    current = next;
                    path.push(current);

                    if neighbours[&current].len() != 2 {
                        break;
                    }
                }

                if path.len() < 2 {
                    break;
                }

                let mut points: Vec<Point> = path.iter().map(|&n| nodes[n]).collect();
                // same direction everywhere, so stripes keep their side
                if points.first() > points.last() {
                    points.reverse();
                }

                let mut min = points[0];
                let mut max = points[0];
                for &(x, y) in &points {
                    min = (min.0.min(x), min.1.min(y));
                    max = (max.0.max(x), max.1.max(y));
                }

                stretches.push(Stretch {
                    routes: routes.clone(),
                    points,
                    min,
                    max,
                });
            }
        }
    }

    stretches
}

const TRAM: Color32 = Color32::from_rgb(200, 60, 45);
const BUS: Color32 = Color32::from_rgb(50, 85, 150);
const EXTRAURBAN: Color32 = Color32::from_rgb(40, 130, 100);

// colors for the lines you pick, in the order you pick them
const HIGHLIGHTS: [Color32; 6] = [
    Color32::from_rgb(230, 25, 75),
    Color32::from_rgb(0, 130, 200),
    Color32::from_rgb(245, 130, 48),
    Color32::from_rgb(60, 180, 75),
    Color32::from_rgb(145, 30, 180),
    Color32::from_rgb(0, 150, 150),
];

fn base_color(data: &MapData, routes: &[usize]) -> Color32 {
    if routes.iter().any(|&r| data.routes[r].kind.contains("Tram")) {
        TRAM
    } else if routes.iter().all(|&r| data.routes[r].extraurban) {
        EXTRAURBAN
    } else {
        BUS
    }
}

/// "4 · 11 · 27 +3"
fn badge_text(data: &MapData, routes: &[usize]) -> String {
    const SHOWN: usize = 5;
    let mut names: Vec<&str> = routes
        .iter()
        .map(|&r| data.routes[r].name.as_str())
        .collect();
    names.sort_by_key(|n| line_order(n));
    names.dedup();

    let mut text = names[..names.len().min(SHOWN)].join(" · ");
    if names.len() > SHOWN {
        text += &format!(" +{}", names.len() - SHOWN);
    }
    text
}

/// Sorts 2 before 10.
fn line_order(name: &str) -> (u32, String) {
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    (digits.parse().unwrap_or(u32::MAX), name.to_string())
}

fn distance_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(0.0001)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

/// Moves a line sideways by `offset` pixels.
fn shifted(points: &[Pos2], offset: f32) -> Vec<Pos2> {
    (0..points.len())
        .map(|i| {
            let before = points[i.saturating_sub(1)];
            let after = points[(i + 1).min(points.len() - 1)];
            let direction = (after - before).normalized();
            points[i] + vec2(-direction.y, direction.x) * offset
        })
        .collect()
}

struct Network<'a> {
    loaded: &'a Loaded,
    show_extraurban: bool,
    selected: &'a [usize],
}

impl Plugin for Network<'_> {
    fn run(
        self: Box<Self>,
        ui: &mut Ui,
        response: &Response,
        projector: &Projector,
        map_memory: &MapMemory,
    ) {
        let zoom = map_memory.zoom() as f32;
        let mouse = response.hover_pos();
        let data = &self.loaded.data;
        let project = |(lon, lat): Point| projector.project(lon_lat(lon, lat)).to_pos2();
        let painter = ui.painter().clone();

        // fade the background map, so the network stands out
        painter.rect_filled(response.rect, 0.0, Color32::from_white_alpha(120));

        let level = if zoom >= 14.5 {
            0
        } else if zoom >= 12.5 {
            1
        } else {
            2
        };
        let scale = ((zoom - 10.0) / 5.0).clamp(0.5, 1.4);
        let screen = response.rect.expand(20.0);

        let mut visible = Vec::new();
        let mut hovered_routes: &[usize] = &[];
        let mut closest = 7.0;

        for stretch in &self.loaded.networks[self.show_extraurban as usize][level] {
            // skip what is off screen
            if !screen.intersects(Rect::from_two_pos(
                project(stretch.min),
                project(stretch.max),
            )) {
                continue;
            }

            let mut points: Vec<Pos2> = Vec::with_capacity(stretch.points.len());
            for (i, &p) in stretch.points.iter().enumerate() {
                let p = project(p);
                let last = i == stretch.points.len() - 1;
                // drop points that would land on the same pixels
                if last || points.last().is_none_or(|q| q.distance(p) > 2.0) {
                    points.push(p);
                }
            }

            if let Some(m) = mouse {
                for w in points.windows(2) {
                    let d = distance_to_segment(m, w[0], w[1]);
                    if d < closest {
                        closest = d;
                        hovered_routes = &stretch.routes;
                    }
                }
            }

            visible.push((stretch, points));
        }

        // the whole network: one line per street, a bit thicker where busier
        for (stretch, points) in &visible {
            let busy = stretch.routes.len().min(8) as f32;
            let mut color = base_color(data, &stretch.routes);
            if !self.selected.is_empty() {
                color = color.gamma_multiply(0.3);
            }
            painter.add(Shape::line(
                points.clone(),
                Stroke::new((3.5 + busy * 0.5) * scale, color),
            ));
        }

        // the picked lines, side by side on top
        for (stretch, points) in &visible {
            let picked: Vec<usize> = self
                .selected
                .iter()
                .enumerate()
                .filter(|(_, r)| stretch.routes.contains(r))
                .map(|(i, _)| i)
                .collect();

            let width = 6.5 * scale;
            for (lane, &pick) in picked.iter().enumerate() {
                let offset = (lane as f32 - (picked.len() as f32 - 1.0) / 2.0) * width;
                painter.add(Shape::line(
                    shifted(points, offset),
                    Stroke::new(width, HIGHLIGHTS[pick % HIGHLIGHTS.len()]),
                ));
            }
        }

        // line numbers, longest streets first, never on top of each other
        if zoom >= 14.0 {
            let length = |p: &[Pos2]| p.windows(2).map(|w| w[0].distance(w[1])).sum::<f32>();
            let mut order: Vec<_> = visible
                .iter()
                .map(|(stretch, points)| (length(points), stretch, points))
                .filter(|(len, ..)| *len > 70.0)
                .collect();
            order.sort_by(|a, b| b.0.total_cmp(&a.0));

            let mut placed: Vec<(Rect, String)> = Vec::new();

            for (len, stretch, points) in order {
                // with a selection, only label the picked lines
                let routes: Vec<usize> = stretch
                    .routes
                    .iter()
                    .copied()
                    .filter(|r| self.selected.is_empty() || self.selected.contains(r))
                    .collect();
                if routes.is_empty() {
                    continue;
                }

                // the point halfway along the stretch
                let mut left = len / 2.0;
                let mut middle = points[0];
                for w in points.windows(2) {
                    let step = w[0].distance(w[1]);
                    if step >= left {
                        middle = w[0] + (w[1] - w[0]) * (left / step.max(0.001));
                        break;
                    }
                    left -= step;
                }

                let text = badge_text(data, &routes);
                let color = base_color(data, &routes);
                let galley =
                    painter.layout_no_wrap(text.clone(), FontId::proportional(11.0), color);
                let badge = Rect::from_center_size(middle, galley.size() + vec2(8.0, 4.0));

                let crowded = placed.iter().any(|(other, label)| {
                    other.expand(6.0).intersects(badge)
                        || (*label == text && other.center().distance(middle) < 250.0)
                });
                if crowded || !response.rect.contains_rect(badge) {
                    continue;
                }

                painter.rect(
                    badge,
                    4.0,
                    Color32::WHITE,
                    Stroke::new(1.0, color),
                    StrokeKind::Inside,
                );
                painter.galley(badge.min + vec2(4.0, 2.0), galley, color);
                placed.push((badge, text));
            }
        }

        let mut hovered_stop = None;

        // too many stops to show when zoomed out
        if zoom >= 15.5 {
            for stop in &data.stops {
                if stop.extraurban && !self.show_extraurban {
                    continue;
                }

                let p = project(stop.pos);
                if !response.rect.contains(p) {
                    continue;
                }

                ui.painter()
                    .circle(p, 3.0, Color32::WHITE, Stroke::new(1.0, Color32::DARK_GRAY));

                if mouse.is_some_and(|m| m.distance(p) < 7.0) {
                    hovered_stop = Some(stop);
                }
            }
        }

        if hovered_stop.is_none() && hovered_routes.is_empty() {
            return;
        }

        response.clone().on_hover_ui_at_pointer(|ui| {
            if let Some(stop) = hovered_stop {
                ui.strong(&stop.name);
                ui.label(format!("ID: {}", stop.id));
                ui.label(format!("Routes: {}", stop.routes.join(", ")));
            } else {
                for &index in hovered_routes {
                    let route = &data.routes[index];
                    ui.label(format!("{} {} {}", route.kind, route.name, route.long_name));
                }
            }
        });
    }
}

struct Fermata {
    tiles: HttpTiles,
    map_memory: MapMemory,
    loaded: Option<Loaded>,
    loaded_rx: Receiver<Loaded>,
    show_extraurban: bool,
    selected: Vec<usize>, // picked lines, as indexes into routes
}

impl Fermata {
    fn new(ctx: Context) -> Self {
        let (tx, loaded_rx) = std::sync::mpsc::channel();
        let thread_ctx = ctx.clone();

        std::thread::spawn(move || {
            let data = load_map_data().expect("Couldn't load GTFS data");
            tx.send(Loaded::new(data)).ok();
            thread_ctx.request_repaint();
        });

        Self {
            tiles: HttpTiles::new(OpenStreetMap, ctx),
            map_memory: MapMemory::default(),
            loaded: None,
            loaded_rx,
            show_extraurban: false,
            selected: Vec::new(),
        }
    }
}

impl App for Fermata {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        if let Ok(loaded) = self.loaded_rx.try_recv() {
            println!(
                "{} routes ({} extraurban), {} stops loaded",
                loaded.data.routes.len(),
                loaded.data.routes.iter().filter(|r| r.extraurban).count(),
                loaded.data.stops.len()
            );
            self.loaded = Some(loaded);
        }

        let mut map = Map::new(
            Some(&mut self.tiles),
            &mut self.map_memory,
            lon_lat(7.6868, 45.0705),
        );

        if let Some(loaded) = &self.loaded {
            map = map.with_plugin(Network {
                loaded,
                show_extraurban: self.show_extraurban,
                selected: &self.selected,
            });
        }

        ui.add(map);

        if self.loaded.is_none() {
            Area::new(Id::unique("loading"))
                .anchor(Align2::RIGHT_TOP, [-10.0, 10.0])
                .show(ui.ctx(), |ui| {
                    Panel::popup(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Loading GTT data...");
                        });
                    });
                });
        }

        Area::new(Id::unique("filters"))
            .anchor(Align2::LEFT_TOP, [10.0, 10.0])
            .show(ui.ctx(), |ui| {
                Panel::popup(ui.style()).show(ui, |ui| {
                    ui.checkbox(&mut self.show_extraurban, "Extraurban lines");

                    let Some(loaded) = &self.loaded else { return };
                    let routes = &loaded.data.routes;

                    // hidden lines can't stay picked
                    self.selected
                        .retain(|&r| self.show_extraurban || !routes[r].extraurban);

                    ui.collapsing("Lines", |ui| {
                        if ui.button("Clear").clicked() {
                            self.selected.clear();
                        }

                        let mut order: Vec<usize> = (0..routes.len())
                            .filter(|&r| self.show_extraurban || !routes[r].extraurban)
                            .collect();
                        order.sort_by_key(|&r| line_order(&routes[r].name));

                        ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                            ui.set_width(220.0);
                            ui.horizontal_wrapped(|ui| {
                                for r in order {
                                    let picked = self.selected.iter().position(|&s| s == r);
                                    if ui
                                        .selectable_label(picked.is_some(), &routes[r].name)
                                        .clicked()
                                    {
                                        match picked {
                                            Some(i) => {
                                                self.selected.remove(i);
                                            }
                                            None => self.selected.push(r),
                                        }
                                    }
                                }
                            });
                        });
                    });
                });
            });

        Area::new(Id::unique("credits"))
            .anchor(Align2::RIGHT_BOTTOM, [-10.0, -10.0])
            .show(ui.ctx(), |ui| {
                Panel::popup(ui.style()).show(ui, |ui| {
                    ui.label("Transit data: GTT (CC BY 4.0) · Map © OpenStreetMap contributors");
                });
            });
    }
}

fn main() -> eframe::Result {
    run_native(
        "Fermata",
        NativeOptions::default(),
        Box::new(|cc| Ok(Box::new(Fermata::new(cc.egui_ctx.clone())))),
    )
}
