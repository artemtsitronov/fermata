//! Loading GTT's feed and turning it into what the app shows.

use crate::matching::{self, Point, Roads};
use gtfs_structures::{Exception, Gtfs, GtfsReader};
use jiff::{
    ToSpan, ZonedDateTime,
    civil::{Date, Weekday},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    error::Error,
    fs,
    path::Path,
    time::Duration,
};

const GTFS_URL: &str = "https://www.gtt.to.it/open_data/gtt_gtfs.zip";
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const CACHE: &str = "mapdata-v7.bin";

#[derive(Serialize, Deserialize)]
pub struct MapData {
    pub routes: Vec<RouteData>,
    pub stops: Vec<StopData>,
    /// For each service, the days it runs.
    pub services: Vec<BTreeSet<Date>>,
}

#[derive(Serialize, Deserialize)]
pub struct RouteData {
    pub name: String,
    pub long_name: String,
    pub kind: Kind,
    pub operator: String,
    pub extraurban: bool,
    /// Paths on the map, snapped to streets.
    pub lines: Vec<Vec<Point>>,
    /// Stop sequences, the most used first.
    pub patterns: Vec<Pattern>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bus,
    Tram,
    Metro,
    Other,
}

#[derive(Serialize, Deserialize)]
pub struct Pattern {
    pub headsign: String,
    pub direction: u8,
    pub stops: Vec<u32>,
    /// Scheduled seconds from the first stop to each stop.
    pub offsets: Vec<u32>,
    /// Start time (seconds after midnight) and service of every trip.
    pub trips: Vec<(u32, u32)>,
    /// Which of the route's paths this follows.
    pub path: Option<usize>,
}

#[derive(Serialize, Deserialize)]
pub struct StopData {
    pub id: String,
    pub name: String,
    pub pos: Point,
    pub routes: Vec<u32>,
}

impl MapData {
    pub fn runs_on(&self, service: u32, date: Date) -> bool {
        self.services[service as usize].contains(&date)
    }
}

pub fn line_length_km(line: &[Point]) -> f64 {
    line.windows(2)
        .map(|w| {
            let (a, b) = (matching::to_meters(w[0]), matching::to_meters(w[1]));
            (b.0 - a.0).hypot(b.1 - a.1)
        })
        .sum::<f64>()
        / 1000.0
}

/// Sorts 2 before 10.
pub fn line_order(name: &str) -> (u32, String) {
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    (digits.parse().unwrap_or(u32::MAX), name.to_string())
}

/// The days each service runs, from two weeks ago to three months ahead.
fn service_days(gtfs: &Gtfs, id: &str, today: Date) -> BTreeSet<Date> {
    let mut days = BTreeSet::new();

    if let Some(c) = gtfs.calendar.get(id) {
        for offset in -14i64..90 {
            let Ok(day) = today.checked_add(offset.days()) else {
                continue;
            };
            let weekly = match day.weekday() {
                Weekday::Monday => c.monday,
                Weekday::Tuesday => c.tuesday,
                Weekday::Wednesday => c.wednesday,
                Weekday::Thursday => c.thursday,
                Weekday::Friday => c.friday,
                Weekday::Saturday => c.saturday,
                Weekday::Sunday => c.sunday,
            };
            if weekly && day >= c.start_date && day <= c.end_date {
                days.insert(day);
            }
        }
    }

    for change in gtfs.calendar_dates.get(id).into_iter().flatten() {
        match change.exception_type {
            Exception::Added => {
                days.insert(change.date);
            }
            Exception::Deleted => {
                days.remove(&change.date);
            }
        }
    }

    days
}

fn build(gtfs: &Gtfs, dir: &Path) -> Result<MapData, Box<dyn Error>> {
    let today = ZonedDateTime::now().date();

    let mut sorted: Vec<_> = gtfs.routes.values().collect();
    sorted.sort_by_key(|r| {
        (
            line_order(r.short_name.as_deref().unwrap_or("")),
            r.id.clone(),
        )
    });
    let route_index: HashMap<&str, usize> = sorted
        .iter()
        .enumerate()
        .map(|(i, r)| (r.id.as_str(), i))
        .collect();

    let mut routes: Vec<RouteData> = sorted
        .iter()
        .map(|route| {
            let operator = gtfs
                .agencies
                .iter()
                .find(|a| a.id == route.agency_id)
                .or_else(|| gtfs.agencies.first())
                .map(|a| a.name.clone())
                .unwrap_or_default();
            let kind = match format!("{:?}", route.route_type).as_str() {
                "Bus" => Kind::Bus,
                "Tramway" => Kind::Tram,
                "Subway" => Kind::Metro,
                _ => Kind::Other,
            };

            RouteData {
                name: route.short_name.clone().unwrap_or_default(),
                long_name: route.long_name.clone().unwrap_or_default(),
                kind,
                extraurban: operator.to_lowercase().contains("extraurban"),
                operator,
                lines: Vec::new(),
                patterns: Vec::new(),
            }
        })
        .collect();

    // only stops with a position
    let mut stop_index: HashMap<&str, u32> = HashMap::new();
    let mut stops = Vec::new();
    for stop in gtfs.stops.values() {
        if let (Some(lon), Some(lat)) = (stop.longitude, stop.latitude) {
            stop_index.insert(&stop.id, stops.len() as u32);
            stops.push(StopData {
                id: stop.id.clone(),
                name: stop.name.clone().unwrap_or_default(),
                pos: (lon, lat),
                routes: Vec::new(),
            });
        }
    }

    let mut services = Vec::new();
    let mut service_index: HashMap<&str, u32> = HashMap::new();
    let mut pattern_index: HashMap<(usize, u8, Vec<u32>), usize> = HashMap::new();
    let mut path_index: HashMap<(usize, &str), usize> = HashMap::new();

    let mut trips: Vec<_> = gtfs.trips.values().collect();
    trips.sort_by(|a, b| a.id.cmp(&b.id));

    for trip in trips {
        let Some(&r) = route_index.get(trip.route_id.as_str()) else {
            continue;
        };

        let path = trip.shape_id.as_deref().and_then(|shape| {
            if let Some(&i) = path_index.get(&(r, shape)) {
                return Some(i);
            }
            let points = gtfs.shapes.get(shape)?;
            routes[r]
                .lines
                .push(points.iter().map(|p| (p.longitude, p.latitude)).collect());
            path_index.insert((r, shape), routes[r].lines.len() - 1);
            Some(routes[r].lines.len() - 1)
        });

        let mut sequence = Vec::new();
        let mut times = Vec::new();
        for st in &trip.stop_times {
            if let Some(&s) = stop_index.get(st.stop.id.as_str()) {
                sequence.push(s);
                times.push(st.departure_time.or(st.arrival_time));
            }
        }
        let Some(start) = times.iter().flatten().next().copied() else {
            continue;
        };

        let service = *service_index.entry(&trip.service_id).or_insert_with(|| {
            services.push(service_days(gtfs, &trip.service_id, today));
            services.len() as u32 - 1
        });

        let direction = u8::from(format!("{:?}", trip.direction_id).contains("Inbound"));
        let p = *pattern_index
            .entry((r, direction, sequence.clone()))
            .or_insert_with(|| {
                // a stop without its own time takes the one before it
                let mut last = start;
                let offsets = times
                    .iter()
                    .map(|t| {
                        last = t.unwrap_or(last);
                        last.saturating_sub(start)
                    })
                    .collect();

                for &s in &sequence {
                    stops[s as usize].routes.push(r as u32);
                }

                routes[r].patterns.push(Pattern {
                    headsign: trip.trip_headsign.clone().unwrap_or_default(),
                    direction,
                    stops: sequence.clone(),
                    offsets,
                    trips: Vec::new(),
                    path,
                });
                routes[r].patterns.len() - 1
            });
        routes[r].patterns[p].trips.push((start, service));
    }

    for stop in &mut stops {
        stop.routes.sort_unstable();
        stop.routes.dedup();
    }
    for route in &mut routes {
        route
            .patterns
            .sort_by_key(|p| std::cmp::Reverse(p.trips.len()));
    }

    // snap buses and trams onto the streets (metro and rail keep their shape)
    let shapes: Vec<(&[Point], bool)> = routes
        .iter()
        .filter(|r| matches!(r.kind, Kind::Bus | Kind::Tram))
        .flat_map(|r| r.lines.iter().map(|l| (l.as_slice(), r.kind == Kind::Tram)))
        .collect();
    let lines: Vec<&[Point]> = shapes.iter().map(|s| s.0).collect();
    let roads = Roads::new(&matching::load_ways(dir, &lines)?);
    println!("Matching {} shapes to streets...", shapes.len());
    let mut matched = roads.match_all(&shapes, dir).into_iter();

    for line in routes
        .iter_mut()
        .filter(|r| matches!(r.kind, Kind::Bus | Kind::Tram))
        .flat_map(|r| &mut r.lines)
    {
        *line = matched.next().ok_or("missing match")?;
    }

    Ok(MapData {
        routes,
        stops,
        services,
    })
}

pub fn load() -> Result<MapData, Box<dyn Error>> {
    let dir = dirs::cache_dir().ok_or("no cache dir")?.join("fermata");
    fs::create_dir_all(&dir)?;
    let cache = dir.join(CACHE);
    let age = |p: &Path| {
        fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()?
            .elapsed()
            .ok()
    };

    // fast path: already processed
    if age(&cache).is_some_and(|a| a < MAX_AGE)
        && let Ok(data) = postcard::from_bytes(&fs::read(&cache)?)
    {
        return Ok(data);
    }

    // slow path: download (unless the zip is recent), parse, save
    let zip = dir.join("gtfs.zip");
    if !age(&zip).is_some_and(|a| a < MAX_AGE) {
        let response = ureq::get(GTFS_URL).call()?;
        let part = dir.join("gtfs.zip.part");
        let mut file = fs::File::create(&part)?;
        std::io::copy(&mut response.into_body().into_reader(), &mut file)?;
        fs::rename(&part, &zip)?;
    }

    let gtfs = GtfsReader::default().read_from_path(&zip)?;
    let data = build(&gtfs, &dir)?;
    fs::write(&cache, postcard::to_stdvec(&data)?)?;

    Ok(data)
}
