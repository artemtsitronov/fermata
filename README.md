https://github.com/user-attachments/assets/5bc1966b-3ec1-437f-94b3-f60fb2c4c7c6

# Fermata

A desktop map of Turin's public transport (GTT), drawn over OpenStreetMap. Written in Rust with [egui](https://github.com/emilk/egui) and [walkers](https://github.com/podusowski/walkers).
This is a personal project of mine.

[DISCLAIMER]: This was heavily developed using AI, but under my directions.

## Features

- All bus and tram lines on the map, matched to the real streets
- Search, show, hide and color lines
- Per line: stops in order, length, scheduled times, headways and variants
- Per stop: the lines serving it and the next timetabled departures
- Network-wide statistics
- Cached data, so later launches are fast

Times come from the timetable. Live bus positions are not shown yet.

## Run

You need a recent stable Rust toolchain.

```sh
cargo run --release
```

The first launch downloads the GTT timetable and the Turin streets, then matches the routes to them. This takes a while.

## Cache

Data is stored in a `fermata` folder inside your system cache directory (`~/.cache/fermata` on Linux). The timetable is refreshed after 7 days and the streets after 30. Delete the folder to start over.

## Data

- Timetable: [GTT open data](https://www.gtt.to.it/open_data/gtt_gtfs.zip), CC BY 4.0
- Map and streets: © [OpenStreetMap contributors](https://www.openstreetmap.org/copyright), ODbL

This is a personal project, not affiliated with GTT.

## License

[MIT](LICENSE). The license covers the code, not the data.
