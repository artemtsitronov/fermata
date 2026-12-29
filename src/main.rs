mod dashboard;
mod data;
mod map;
mod matching;

use dashboard::Dashboard;
use data::MapData;
use eframe::{
    App, Frame, NativeOptions,
    egui::{Align2, Area, Context, Frame as Card, Id, Panel, Ui},
    run_native,
};
use map::{Click, Geometry, Network, Transit};
use std::sync::mpsc::Receiver;
use walkers::{HttpTiles, Map, MapMemory, lon_lat, sources::OpenStreetMap};

struct Loaded {
    data: MapData,
    dashboard: Dashboard,
    geometry: Geometry,
    network: Network,
}

impl Loaded {
    fn new(data: MapData) -> Self {
        let dashboard = Dashboard::new(&data);
        let geometry = Geometry::new(&data);
        let network = Network::new(&data, &geometry, &dashboard.visible);
        Self {
            data,
            dashboard,
            geometry,
            network,
        }
    }
}

struct Fermata {
    tiles: HttpTiles,
    map_memory: MapMemory,
    loaded: Option<Loaded>,
    loaded_rx: Receiver<Result<Loaded, String>>,
    error: Option<String>,
}

impl Fermata {
    fn new(ctx: Context) -> Self {
        let (tx, loaded_rx) = std::sync::mpsc::channel();
        let thread_ctx = ctx.clone();

        std::thread::spawn(move || {
            let loaded = data::load().map(Loaded::new).map_err(|e| e.to_string());
            tx.send(loaded).ok();
            thread_ctx.request_repaint();
        });

        Self {
            tiles: HttpTiles::new(OpenStreetMap, ctx),
            map_memory: MapMemory::default(),
            loaded: None,
            loaded_rx,
            error: None,
        }
    }
}

impl App for Fermata {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        if let Ok(result) = self.loaded_rx.try_recv() {
            match result {
                Ok(loaded) => self.loaded = Some(loaded),
                Err(error) => {
                    eprintln!("Couldn't load GTT data: {error}");
                    self.error = Some(error);
                }
            }
        }

        // the dashboard takes the left side, the map gets the rest
        if let Some(loaded) = &mut self.loaded {
            Panel::left("dashboard")
                .default_size(340.0)
                .show(ui, |ui| loaded.dashboard.ui(ui, &loaded.data));
        }

        let mut click = None;
        let highlighted = self
            .loaded
            .as_ref()
            .map_or_else(Vec::new, |l| l.dashboard.highlighted());
        let mut map = Map::new(
            Some(&mut self.tiles),
            &mut self.map_memory,
            lon_lat(7.6868, 45.0705),
        );

        let mut route_stops: &[u32] = &[];
        if let Some(loaded) = &self.loaded {
            let dashboard = &loaded.dashboard;
            if dashboard.tab == dashboard::Tab::Lines
                && let Some(r) = dashboard.open_line
                && let Some(pattern) = loaded.data.routes[r].patterns.get(dashboard.pattern)
            {
                route_stops = &pattern.stops;
            }
            map = map.with_plugin(Transit {
                data: &loaded.data,
                network: &loaded.network,
                geometry: &loaded.geometry,
                highlighted: &highlighted,
                route_stops,
                focus_stop: dashboard.open_stop,
                click: &mut click,
            });
        }
        ui.add(map);

        if let Some(loaded) = &mut self.loaded {
            match click {
                Some(Click::Line(r)) => loaded.dashboard.show_line(r),
                Some(Click::Stop(s)) => loaded.dashboard.show_stop(s),
                None => {}
            }
            if let Some(((lon, lat), zoom)) = loaded.dashboard.go_to.take() {
                self.map_memory.center_at(lon_lat(lon, lat));
                self.map_memory.set_zoom(zoom).ok();
                ui.ctx().request_repaint();
            }
            if std::mem::take(&mut loaded.dashboard.changed) {
                loaded.network =
                    Network::new(&loaded.data, &loaded.geometry, &loaded.dashboard.visible);
                ui.ctx().request_repaint();
            }
        } else {
            Area::new(Id::unique("loading"))
                .anchor(Align2::RIGHT_TOP, [-10.0, 10.0])
                .show(ui.ctx(), |ui| {
                    Card::popup(ui.style()).show(ui, |ui| match &self.error {
                        Some(error) => {
                            ui.label(format!("Couldn't load GTT data: {error}"));
                        }
                        None => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Loading GTT data...");
                            });
                        }
                    });
                });
        }

        Area::new(Id::unique("credits"))
            .anchor(Align2::RIGHT_BOTTOM, [-10.0, -10.0])
            .show(ui.ctx(), |ui| {
                Card::popup(ui.style()).show(ui, |ui| {
                    ui.label(
                        "Transit data: GTT (CC BY 4.0) · Map and streets © OpenStreetMap contributors",
                    );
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
