use std::sync::mpsc::Receiver;

use eframe::{
    App, Frame, NativeOptions,
    egui::{Align2, Area, Context, Frame as Panel, Id, Ui},
    run_native,
};
use gtfs_realtime::FeedMessage;
use gtfs_structures::Gtfs;
use prost::Message;
use std::{fs, path::PathBuf, time::Duration};
use walkers::{HttpTiles, Map, MapMemory, lon_lat, sources::OpenStreetMap};

fn cached_gtfs() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let dir = dirs::cache_dir().ok_or("no cache dir")?.join("fermata");
    fs::create_dir_all(&dir)?;
    let path = dir.join("gtfs.zip");

    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < Duration::from_secs(24 * 60 * 60));

    if !fresh {
        let response = ureq::get("https://www.gtt.to.it/open_data/gtt_gtfs.zip").call()?;
        let tmp = dir.join("gtfs.zip.part");
        let mut file = fs::File::create(&tmp)?;
        std::io::copy(&mut response.into_body().into_reader(), &mut file)?;
        fs::rename(&tmp, &path)?;
    }

    Ok(path)
}

struct Fermata {
    tiles: HttpTiles,
    map_memory: MapMemory,
    gtfs: Option<Gtfs>,
    gtfs_rx: Receiver<Gtfs>,
}

impl Fermata {
    fn new(ctx: Context) -> Self {
        let (tx, gtfs_rx) = std::sync::mpsc::channel();
        let thread_ctx = ctx.clone();

        std::thread::spawn(move || {
            let path = cached_gtfs().expect("Couldn't download GTFS");
            let gtfs = Gtfs::from_path(path).expect("Couldn't read GTFS");
            tx.send(gtfs).ok();
            thread_ctx.request_repaint();
        });

        Self {
            tiles: HttpTiles::new(OpenStreetMap, ctx),
            map_memory: MapMemory::default(),
            gtfs: None,
            gtfs_rx,
        }
    }
}

impl App for Fermata {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut Frame) {
        if let Ok(gtfs) = self.gtfs_rx.try_recv() {
            println!("{} stops loaded", gtfs.stops.len());
            self.gtfs = Some(gtfs);
        }

        ui.add(Map::new(
            Some(&mut self.tiles),
            &mut self.map_memory,
            lon_lat(7.6868, 45.0705),
        ));

        if self.gtfs.is_none() {
            Area::new(Id::new("loading"))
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

        Area::new(Id::new("credits"))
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
