use eframe::{
    App, Frame, NativeOptions,
    egui::{Align2, Area, Color32, Context, Frame as Panel, Id, Pos2, Response, Shape, Stroke, Ui},
    run_native,
};
use gtfs_structures::{Gtfs, GtfsReader};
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
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

const PALETTE: [[u8; 3]; 8] = [
    [230, 25, 75],
    [60, 140, 60],
    [0, 110, 200],
    [245, 130, 48],
    [145, 30, 180],
    [0, 140, 140],
    [200, 40, 160],
    [130, 90, 40],
];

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
    color: [u8; 3],
    lines: Vec<Vec<(f64, f64)>>, // (lon, lat)
}

#[derive(Serialize, Deserialize)]
struct StopData {
    id: String,
    name: String,
    pos: (f64, f64), // (lon, lat)
    routes: Vec<String>,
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

    let mut sorted: Vec<_> = gtfs.routes.values().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let routes = sorted
        .into_iter()
        .enumerate()
        .map(|(i, route)| {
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
                color: route
                    .color
                    .map(|c| [c.r, c.g, c.b])
                    .unwrap_or(PALETTE[i % PALETTE.len()]),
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
    let cache = dir.join("mapdata-v2.bin");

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

fn distance_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(0.0001)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

struct Network<'a> {
    data: &'a MapData,
}

impl Plugin for Network<'_> {
    fn run(
        self: Box<Self>,
        ui: &mut Ui,
        response: &Response,
        projector: &Projector,
        map_memory: &MapMemory,
    ) {
        let mouse = response.hover_pos();
        let project = |(lon, lat): (f64, f64)| projector.project(lon_lat(lon, lat)).to_pos2();

        let mut hovered_routes = Vec::new();

        for route in &self.data.routes {
            let [r, g, b] = route.color;
            let stroke = Stroke::new(3.0, Color32::from_rgb(r, g, b));
            let mut hit = false;

            for line in &route.lines {
                let points: Vec<Pos2> = line.iter().map(|&p| project(p)).collect();

                if let Some(m) = mouse {
                    hit |= points
                        .windows(2)
                        .any(|w| distance_to_segment(m, w[0], w[1]) < 6.0);
                }

                ui.painter().add(Shape::line(points, stroke));
            }

            if hit {
                hovered_routes.push(route);
            }
        }

        let mut hovered_stop = None;

        // too many stops to show when zoomed out
        if map_memory.zoom() >= 15.0 {
            for stop in &self.data.stops {
                let p = project(stop.pos);

                if !response.rect.contains(p) {
                    continue;
                }

                ui.painter()
                    .circle(p, 4.0, Color32::WHITE, Stroke::new(1.5, Color32::BLACK));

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
                for route in &hovered_routes {
                    ui.label(format!("{} {} {}", route.kind, route.name, route.long_name));
                }
            }
        });
    }
}

struct Fermata {
    tiles: HttpTiles,
    map_memory: MapMemory,
    data: Option<MapData>,
    data_rx: Receiver<MapData>,
}

impl Fermata {
    fn new(ctx: Context) -> Self {
        let (tx, data_rx) = std::sync::mpsc::channel();
        let thread_ctx = ctx.clone();

        std::thread::spawn(move || {
            let data = load_map_data().expect("Couldn't load GTFS data");
            tx.send(data).ok();
            thread_ctx.request_repaint();
        });

        Self {
            tiles: HttpTiles::new(OpenStreetMap, ctx),
            map_memory: MapMemory::default(),
            data: None,
            data_rx,
        }
    }
}

impl App for Fermata {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        if let Ok(data) = self.data_rx.try_recv() {
            println!(
                "{} routes, {} stops loaded",
                data.routes.len(),
                data.stops.len()
            );
            self.data = Some(data);
        }

        let mut map = Map::new(
            Some(&mut self.tiles),
            &mut self.map_memory,
            lon_lat(7.6868, 45.0705),
        );

        if let Some(data) = &self.data {
            map = map.with_plugin(Network { data });
        }

        ui.add(map);

        if self.data.is_none() {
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
