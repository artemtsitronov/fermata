mod matching;

use eframe::{
    App, Frame, NativeOptions,
    egui::{
        Align2, Area, Color32, Context, FontId, Frame as Panel, Id, Pos2, Rect, Response,
        ScrollArea, Shape, Stroke, StrokeKind, Ui, vec2,
    },
    run_native,
};
use gtfs_structures::{Gtfs, GtfsReader};
use matching::{Point, Roads};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    error::Error,
    fs,
    path::Path,
    sync::mpsc::Receiver,
    time::Duration,
};
use walkers::{HttpTiles, Map, MapMemory, Plugin, Projector, lon_lat, sources::OpenStreetMap};

const GTFS_URL: &str = "https://www.gtt.to.it/open_data/gtt_gtfs.zip";
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

// how close (in meters) two lines must be to count as the same street,
// from the most detailed level to the least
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
    lines: Vec<Vec<Point>>,
}

#[derive(Serialize, Deserialize)]
struct StopData {
    id: String,
    name: String,
    pos: (f64, f64), // (lon, lat)
    routes: Vec<String>,
    extraurban: bool, // served only by extraurban routes
}

fn build_map_data(gtfs: &Gtfs, dir: &Path) -> Result<MapData, Box<dyn Error>> {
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

    let mut routes: Vec<RouteData> = sorted
        .into_iter()
        .map(|route| {
            // many shapes are identical, so keep each one once
            let mut seen = HashSet::new();
            let lines = shape_ids
                .get(route.id.as_str())
                .into_iter()
                .flatten()
                .filter_map(|id| gtfs.shapes.get(*id))
                .map(|points| {
                    points
                        .iter()
                        .map(|p| (p.longitude, p.latitude))
                        .collect::<Vec<Point>>()
                })
                .filter(|line| seen.insert(line.iter().map(|&p| key(p)).collect::<Vec<_>>()))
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

    // snap every shape onto the streets
    let shapes: Vec<(&[Point], bool)> = routes
        .iter()
        .flat_map(|r| {
            let tram = r.kind.contains("Tram");
            r.lines.iter().map(move |l| (l.as_slice(), tram))
        })
        .collect();
    let lines: Vec<&[Point]> = shapes.iter().map(|s| s.0).collect();
    let roads = Roads::new(&matching::load_ways(dir, &lines)?);

    println!("Matching {} shapes to streets...", shapes.len());
    let started = std::time::Instant::now();
    let mut matched = roads.match_all(&shapes, dir).into_iter();
    println!("Matching took {:?}", started.elapsed());

    for line in routes.iter_mut().flat_map(|r| &mut r.lines) {
        *line = matched.next().ok_or("missing match")?;
    }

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

    Ok(MapData { routes, stops })
}

/// A position rounded to about a meter, to recognise the same point twice.
fn key((lon, lat): Point) -> (i64, i64) {
    ((lon * 1e5).round() as i64, (lat * 1e5).round() as i64)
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
    let cache = dir.join("mapdata-v6.bin");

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
    let data = build_map_data(&gtfs, &dir)?;
    fs::write(&cache, postcard::to_stdvec(&data)?)?;

    Ok(data)
}

/// A piece of a route's path, with its bounding box for quick skipping.
struct Piece {
    points: Vec<Point>,
    min: Point,
    max: Point,
}

impl Piece {
    fn new(points: Vec<Point>) -> Self {
        let mut min = points[0];
        let mut max = points[0];
        for &(x, y) in &points {
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }
        Self { points, min, max }
    }
}

/// Cuts a line into short pieces, so off screen parts cost nothing.
fn cut(line: &[Point]) -> impl Iterator<Item = Piece> {
    (0..line.len().saturating_sub(1))
        .step_by(32)
        .map(move |start| Piece::new(line[start..line.len().min(start + 33)].to_vec()))
}

/// Somewhere to put a label, and the routes passing there.
struct Spot {
    at: Point,
    routes: Vec<usize>,
}

struct Network {
    base: Vec<(Color32, Piece)>, // every street drawn once, trams last
    spots: Vec<Spot>,
}

impl Network {
    fn new(routes: &[RouteData], extraurban: bool) -> Self {
        let mut order: Vec<usize> = (0..routes.len())
            .filter(|&r| extraurban || !routes[r].extraurban)
            .collect();
        // trams claim their streets first, so those come out red
        order.sort_by_key(|&r| !routes[r].kind.contains("Tram"));

        let mut drawn = HashSet::new();
        let mut base = Vec::new();
        let mut cells: HashMap<(i64, i64), (Point, BTreeSet<usize>)> = HashMap::new();

        for r in order {
            let color = base_color(&routes[r]);

            for line in &routes[r].lines {
                // keep only the runs no other line has drawn yet
                let mut run: Vec<Point> = Vec::new();
                for pair in line.windows(2) {
                    let (a, b) = (key(pair[0]), key(pair[1]));
                    if drawn.insert((a.min(b), a.max(b))) {
                        if run.is_empty() {
                            run.push(pair[0]);
                        }
                        run.push(pair[1]);
                    } else {
                        base.extend(cut(&run).map(|p| (color, p)));
                        run.clear();
                    }
                }
                base.extend(cut(&run).map(|p| (color, p)));

                // squares of about 200 meters, for the labels
                for &(lon, lat) in line {
                    let cell = ((lon * 400.0) as i64, (lat * 550.0) as i64);
                    cells
                        .entry(cell)
                        .or_insert_with(|| ((lon, lat), BTreeSet::new()))
                        .1
                        .insert(r);
                }
            }
        }

        base.reverse();

        let mut spots: Vec<Spot> = cells
            .into_values()
            .map(|(at, routes)| Spot {
                at,
                routes: routes.into_iter().collect(),
            })
            .collect();
        // busiest places get their label first
        spots.sort_by(|a, b| {
            (b.routes.len(), a.at.0)
                .partial_cmp(&(a.routes.len(), b.at.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        Self { base, spots }
    }
}

struct Loaded {
    data: MapData,
    networks: [Network; 2],  // urban only, everything
    pieces: Vec<Vec<Piece>>, // per route, for hovering and picking
}

impl Loaded {
    fn new(data: MapData) -> Self {
        let networks = [false, true].map(|extra| Network::new(&data.routes, extra));
        let pieces = data
            .routes
            .iter()
            .map(|r| r.lines.iter().flat_map(|l| cut(l)).collect())
            .collect();

        Self {
            data,
            networks,
            pieces,
        }
    }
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

fn base_color(route: &RouteData) -> Color32 {
    if route.kind.contains("Tram") {
        TRAM
    } else if route.extraurban {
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

/// Moves a line sideways by `offset` pixels, to the same side whichever way
/// the line runs.
fn shifted(points: &[Pos2], offset: f32) -> Vec<Pos2> {
    (0..points.len())
        .map(|i| {
            let before = points[i.saturating_sub(1)];
            let after = points[(i + 1).min(points.len() - 1)];
            let direction = (after - before).normalized();
            let mut side = vec2(-direction.y, direction.x);
            if side.x + side.y * 0.2 < 0.0 {
                side = -side;
            }
            points[i] + side * offset
        })
        .collect()
}

struct Transit<'a> {
    loaded: &'a Loaded,
    show_extraurban: bool,
    selected: &'a [usize],
}

impl Plugin for Transit<'_> {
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
        let network = &self.loaded.networks[self.show_extraurban as usize];
        let painter = ui.painter().clone();
        let screen = response.rect.expand(20.0);

        let project = |(lon, lat): Point| projector.project(lon_lat(lon, lat)).to_pos2();
        let on_screen = |piece: &Piece| {
            screen.intersects(Rect::from_two_pos(project(piece.min), project(piece.max)))
        };
        // skips points that would land on the same pixels
        let path = |piece: &Piece| {
            let mut points: Vec<Pos2> = Vec::with_capacity(piece.points.len());
            for (i, &p) in piece.points.iter().enumerate() {
                let p = project(p);
                if i + 1 == piece.points.len() || points.last().is_none_or(|q| q.distance(p) > 2.0)
                {
                    points.push(p);
                }
            }
            points
        };

        // fade the background map, so the network stands out
        painter.rect_filled(response.rect, 0.0, Color32::from_white_alpha(120));

        let scale = ((zoom - 10.0) / 5.0).clamp(0.4, 1.3);

        // the whole network
        for (color, piece) in network.base.iter().filter(|(_, p)| on_screen(p)) {
            // solid colors, so overlapping lines look like one
            let color = if self.selected.is_empty() {
                *color
            } else {
                color.lerp_to_gamma(Color32::WHITE, 0.65)
            };
            painter.add(Shape::line(path(piece), Stroke::new(5.0 * scale, color)));
        }

        // the picked lines, each a bit to the side of the others
        let width = 5.0 * scale;
        for (lane, &route) in self.selected.iter().enumerate() {
            let offset = (lane as f32 - (self.selected.len() as f32 - 1.0) / 2.0) * width;
            let color = HIGHLIGHTS[lane % HIGHLIGHTS.len()];

            for piece in self.loaded.pieces[route].iter().filter(|p| on_screen(p)) {
                painter.add(Shape::line(
                    shifted(&path(piece), offset),
                    Stroke::new(width, color),
                ));
            }
        }

        // line numbers, never on top of each other
        if zoom >= 14.0 {
            let mut placed: Vec<(Rect, String)> = Vec::new();

            for spot in &network.spots {
                let at = project(spot.at);
                if !response.rect.contains(at) {
                    continue;
                }

                // with a selection, only label the picked lines
                let routes: Vec<usize> = spot
                    .routes
                    .iter()
                    .copied()
                    .filter(|r| self.selected.is_empty() || self.selected.contains(r))
                    .collect();
                if routes.is_empty() {
                    continue;
                }

                let text = badge_text(data, &routes);
                let color = base_color(&data.routes[routes[0]]);
                let galley =
                    painter.layout_no_wrap(text.clone(), FontId::proportional(11.0), color);
                let badge = Rect::from_center_size(at, galley.size() + vec2(8.0, 4.0));

                let crowded = placed.iter().any(|(other, label)| {
                    other.expand(40.0).intersects(badge)
                        || (*label == text && other.center().distance(at) < 300.0)
                });
                if crowded {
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

                painter.circle(p, 3.0, Color32::WHITE, Stroke::new(1.0, Color32::DARK_GRAY));

                if mouse.is_some_and(|m| m.distance(p) < 7.0) {
                    hovered_stop = Some(stop);
                }
            }
        }

        // every route passing under the mouse
        let hovered_routes: Vec<usize> = match mouse {
            Some(m) => (0..data.routes.len())
                .filter(|&r| self.show_extraurban || !data.routes[r].extraurban)
                .filter(|&r| {
                    self.loaded.pieces[r]
                        .iter()
                        .filter(|p| {
                            Rect::from_two_pos(project(p.min), project(p.max))
                                .expand(8.0)
                                .contains(m)
                        })
                        .any(|p| {
                            path(p)
                                .windows(2)
                                .any(|w| distance_to_segment(m, w[0], w[1]) < 7.0)
                        })
                })
                .collect(),
            None => Vec::new(),
        };

        if hovered_stop.is_none() && hovered_routes.is_empty() {
            return;
        }

        response.clone().on_hover_ui_at_pointer(|ui| {
            if let Some(stop) = hovered_stop {
                ui.strong(&stop.name);
                ui.label(format!("ID: {}", stop.id));
                ui.label(format!("Routes: {}", stop.routes.join(", ")));
            } else {
                for &index in &hovered_routes {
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
            map = map.with_plugin(Transit {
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
                    ui.label("Transit data: GTT (CC BY 4.0) · Map and streets © OpenStreetMap contributors");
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
