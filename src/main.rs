use eframe::{
    App, Frame, NativeOptions,
    egui::{CentralPanel, Context, Ui},
    run_native,
};
use walkers::{HttpTiles, Map, MapMemory, Position, lon_lat, sources::OpenStreetMap};

struct Fermata {
    tiles: HttpTiles,
    map_memory: MapMemory,
}

impl Fermata {
    fn new(ctx: Context) -> Self {
        Self {
            tiles: HttpTiles::new(OpenStreetMap, ctx),
            map_memory: MapMemory::default(),
        }
    }
}

impl App for Fermata {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        ui.add(Map::new(
            Some(&mut self.tiles),
            &mut self.map_memory,
            lon_lat(7.6868, 45.0705),
        ));
    }
}

fn main() -> eframe::Result {
    run_native(
        "Fermata",
        NativeOptions::default(),
        Box::new(|cc| Ok(Box::new(Fermata::new(cc.egui_ctx.clone())))),
    )
}
