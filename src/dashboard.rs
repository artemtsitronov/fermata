//! The side panel: searching, choosing lines, and all the numbers.

use crate::data::{Kind, MapData, Pattern, line_length_km, line_order};
use crate::map::{HIGHLIGHTS, base_color};
use crate::matching::{Point, to_meters};
use eframe::egui::{Button, Color32, ComboBox, Grid, RichText, ScrollArea, TextEdit, Ui};
use jiff::{ZonedDateTime, civil::Date};

#[derive(PartialEq, Clone, Copy)]
pub enum Tab {
    Lines,
    Stops,
    Network,
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum Sort {
    Number,
    Stops,
    Length,
    Trips,
}

struct Departure {
    at: u32,
    route: usize,
    towards: String,
}

/// Facts about a line that are worth computing only once.
pub struct Summary {
    pub stops: usize,
    pub km: f64,
    pub trips_today: usize,
}

pub struct Dashboard {
    pub tab: Tab,
    pub search: String,
    pub stop_search: String,
    pub sort: Sort,
    pub visible: Vec<bool>,
    pub picked: Vec<usize>,
    pub open_line: Option<usize>,
    pub pattern: usize,
    pub open_stop: Option<usize>,
    pub summaries: Vec<Summary>,
    /// Stops in use, by name, with the name in lower case for searching.
    stop_order: Vec<(usize, String)>,
    /// Departures of the open stop, and the stop and minute they are for.
    departures: (usize, u32, Vec<Departure>),
    /// Set when the map should move somewhere: the center and the zoom.
    pub go_to: Option<(Point, f64)>,
    /// Set when lines were switched on or off.
    pub changed: bool,
}

fn now() -> (Date, u32) {
    let now = ZonedDateTime::now();
    let seconds = [now.hour(), now.minute(), now.second()]
        .iter()
        .fold(0, |total, &part| total * 60 + part as u32);
    (now.date(), seconds)
}

fn clock(seconds: u32) -> String {
    format!("{:02}:{:02}", seconds / 3600 % 24, seconds / 60 % 60)
}

/// The length of the path a pattern follows.
fn pattern_km(data: &MapData, r: usize, pattern: &Pattern) -> f64 {
    pattern
        .path
        .map_or(0.0, |i| line_length_km(&data.routes[r].lines[i]))
}

/// Start times today, of the patterns going one way.
fn starts_today(data: &MapData, r: usize, direction: u8, day: Date) -> Vec<u32> {
    let mut starts: Vec<u32> = data.routes[r]
        .patterns
        .iter()
        .filter(|p| p.direction == direction)
        .flat_map(|p| &p.trips)
        .filter(|(_, service)| data.runs_on(*service, day))
        .map(|&(start, _)| start)
        .collect();
    starts.sort_unstable();
    starts
}

/// The next 40 departures: start of each trip plus the usual time to get here.
fn departures(data: &MapData, s: usize) -> Vec<Departure> {
    let (today, seconds) = now();
    let yesterday = today.yesterday().unwrap_or(today);
    let mut found: Vec<(u32, usize, &str)> = Vec::new();

    for &r in &data.stops[s].routes {
        for pattern in &data.routes[r as usize].patterns {
            let Some(i) = pattern.stops.iter().position(|&x| x as usize == s) else {
                continue;
            };
            // nobody departs from the end of the line
            if i + 1 == pattern.stops.len() {
                continue;
            }
            let end = pattern
                .stops
                .last()
                .map_or("", |&x| data.stops[x as usize].name.as_str());
            let towards = if pattern.headsign.is_empty() {
                end
            } else {
                &pattern.headsign
            };
            for &(start, service) in &pattern.trips {
                let at = start + pattern.offsets[i];
                // trips after midnight belong to the day before
                for (day, shift) in [(today, 0), (yesterday, 86_400)] {
                    if data.runs_on(service, day) && at >= seconds + shift {
                        found.push((at - shift, r as usize, towards));
                    }
                }
            }
        }
    }

    found.sort_unstable();
    found
        .into_iter()
        .take(40)
        .map(|(at, route, towards)| Departure {
            at,
            route,
            towards: towards.to_string(),
        })
        .collect()
}

impl Dashboard {
    pub fn new(data: &MapData) -> Self {
        let (today, _) = now();
        let summaries = data
            .routes
            .iter()
            .enumerate()
            .map(|(r, route)| Summary {
                stops: route.patterns.first().map_or(0, |p| p.stops.len()),
                km: route
                    .patterns
                    .first()
                    .map_or(0.0, |p| pattern_km(data, r, p)),
                trips_today: route
                    .patterns
                    .iter()
                    .flat_map(|p| &p.trips)
                    .filter(|(_, s)| data.runs_on(*s, today))
                    .count(),
            })
            .collect();

        let mut stop_order: Vec<(usize, String)> = data
            .stops
            .iter()
            .enumerate()
            .filter(|(_, s)| !s.routes.is_empty())
            .map(|(i, s)| (i, s.name.to_lowercase()))
            .collect();
        stop_order.sort_by(|a, b| a.1.cmp(&b.1));

        Self {
            stop_order,
            departures: (usize::MAX, 0, Vec::new()),
            tab: Tab::Lines,
            search: String::new(),
            stop_search: String::new(),
            sort: Sort::Number,
            visible: data.routes.iter().map(|r| !r.extraurban).collect(),
            picked: Vec::new(),
            open_line: None,
            pattern: 0,
            open_stop: None,
            summaries,
            go_to: None,
            changed: false,
        }
    }

    pub fn show_line(&mut self, r: usize) {
        self.tab = Tab::Lines;
        self.open_line = Some(r);
        self.pattern = 0;
        self.open_stop = None;
    }

    /// Opens a line and brings all of it into view.
    pub fn focus_line(&mut self, data: &MapData, r: usize) {
        self.show_line(r);
        let route = &data.routes[r];
        let Some(path) = route.patterns.first().and_then(|p| p.path) else {
            return;
        };
        let line = &route.lines[path];
        let Some(&first) = line.first() else { return };
        let (mut min, mut max) = (first, first);
        for &(x, y) in line {
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
        }

        let (a, b) = (to_meters(min), to_meters(max));
        let span = (b.0 - a.0).max(b.1 - a.1).max(100.0);
        // meters per pixel around Turin is about 110690 / 2^zoom
        let zoom = (110_690.0 * 650.0 / span).log2().clamp(10.0, 16.0);
        self.go_to = Some((((min.0 + max.0) / 2.0, (min.1 + max.1) / 2.0), zoom));
    }

    fn focus_stop(&mut self, data: &MapData, s: usize) {
        self.open_stop = Some(s);
        self.go_to = Some((data.stops[s].pos, 16.5));
    }

    pub fn show_stop(&mut self, s: usize) {
        self.tab = Tab::Stops;
        self.open_stop = Some(s);
    }

    /// The lines to color on the map.
    pub fn highlighted(&self) -> Vec<usize> {
        match self.open_line {
            Some(r) if self.tab == Tab::Lines => vec![r],
            _ => self.picked.clone(),
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, data: &MapData) {
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Lines, "Lines");
            ui.selectable_value(&mut self.tab, Tab::Stops, "Stops");
            ui.selectable_value(&mut self.tab, Tab::Network, "Network");
        });
        ui.separator();

        match (self.tab, self.open_line, self.open_stop) {
            (Tab::Lines, Some(r), _) => self.line_page(ui, data, r),
            (Tab::Lines, None, _) => self.line_list(ui, data),
            (Tab::Stops, _, Some(s)) => self.stop_page(ui, data, s),
            (Tab::Stops, _, None) => self.stop_list(ui, data),
            (Tab::Network, ..) => self.network_page(ui, data),
        }
    }

    fn matching_lines(&self, data: &MapData) -> Vec<usize> {
        // several words or numbers separated by commas all count
        let terms: Vec<String> = self
            .search
            .split(',')
            .map(|t| t.trim().to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();

        let mut found: Vec<usize> = (0..data.routes.len())
            .filter(|&r| {
                let route = &data.routes[r];
                terms.is_empty()
                    || terms.iter().any(|t| {
                        route.name.to_lowercase().starts_with(t)
                            || (t.len() > 2 && route.long_name.to_lowercase().contains(t))
                    })
            })
            .collect();

        match self.sort {
            Sort::Number => found.sort_by_key(|&r| line_order(&data.routes[r].name)),
            Sort::Stops => found.sort_by_key(|&r| std::cmp::Reverse(self.summaries[r].stops)),
            Sort::Length => {
                found.sort_by(|&a, &b| self.summaries[b].km.total_cmp(&self.summaries[a].km))
            }
            Sort::Trips => found.sort_by_key(|&r| std::cmp::Reverse(self.summaries[r].trips_today)),
        }
        found
    }

    fn line_list(&mut self, ui: &mut Ui, data: &MapData) {
        ui.add(
            TextEdit::singleline(&mut self.search)
                .hint_text("Search: 4, 15, 68  or a place")
                .desired_width(f32::INFINITY),
        );
        let found = self.matching_lines(data);

        // switching whole groups on and off
        ui.horizontal_wrapped(|ui| {
            let groups: [(&str, fn(Kind, bool) -> bool); 4] = [
                ("Bus", |k, extra| k == Kind::Bus && !extra),
                ("Tram", |k, _| k == Kind::Tram),
                ("Metro", |k, _| k == Kind::Metro),
                ("Extraurban", |_, extra| extra),
            ];
            for (label, belongs) in groups {
                let members: Vec<usize> = (0..data.routes.len())
                    .filter(|&r| belongs(data.routes[r].kind, data.routes[r].extraurban))
                    .collect();
                if members.is_empty() {
                    continue;
                }
                let on = members.iter().all(|&r| self.visible[r]);
                if ui.selectable_label(on, label).clicked() {
                    for r in members {
                        self.visible[r] = !on;
                    }
                    self.changed = true;
                }
            }
        });

        ui.horizontal_wrapped(|ui| {
            if ui.button("Show all").clicked() {
                self.visible.fill(true);
                self.changed = true;
            }
            if ui.button("Hide all").clicked() {
                self.visible.fill(false);
                self.picked.clear();
                self.changed = true;
            }
            if ui
                .button("Only these")
                .on_hover_text("Show just the search results")
                .clicked()
            {
                self.visible.fill(false);
                for &r in &found {
                    self.visible[r] = true;
                }
                self.changed = true;
            }
            if ui.button("Invert").clicked() {
                self.visible.iter_mut().for_each(|v| *v = !*v);
                self.changed = true;
            }
            if ui.button("Clear colors").clicked() {
                self.picked.clear();
            }
        });

        ui.horizontal(|ui| {
            ui.label(format!(
                "{} found, {} shown",
                found.len(),
                self.visible.iter().filter(|&&v| v).count()
            ));
            ComboBox::from_id_salt("sort")
                .selected_text(format!("Sort: {:?}", self.sort))
                .show_ui(ui, |ui| {
                    for sort in [Sort::Number, Sort::Stops, Sort::Length, Sort::Trips] {
                        ui.selectable_value(&mut self.sort, sort, format!("{sort:?}"));
                    }
                });
        });
        ui.weak("☑ on map · ● color it · click a line for details");
        ui.separator();

        let height = ui.spacing().interact_size.y;
        ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, height, found.len(), |ui, rows| {
                for &r in &found[rows] {
                    let route = &data.routes[r];
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut self.visible[r], "").changed() {
                            self.changed = true;
                        }
                        let lane = self.picked.iter().position(|&p| p == r);
                        let dot = lane.map_or(Color32::GRAY, |i| HIGHLIGHTS[i % HIGHLIGHTS.len()]);
                        let mark = if lane.is_some() { "●" } else { "○" };
                        if ui
                            .add(Button::new(RichText::new(mark).color(dot)).frame(false))
                            .clicked()
                        {
                            match lane {
                                Some(i) => {
                                    self.picked.remove(i);
                                }
                                None => self.picked.push(r),
                            }
                        }
                        let name = RichText::new(&route.name).strong().color(base_color(route));
                        let number = ui.add_sized([52.0, height], Button::new(name));
                        let info = format!(
                            "{} stops · {:.1} km · {} trips",
                            self.summaries[r].stops,
                            self.summaries[r].km,
                            self.summaries[r].trips_today
                        );
                        let info = ui.add(Button::new(info).frame(false).truncate());
                        if number.clicked() || info.clicked() {
                            self.focus_line(data, r);
                        }
                    });
                }
            });
    }

    fn line_page(&mut self, ui: &mut Ui, data: &MapData, r: usize) {
        let route = &data.routes[r];
        if ui.button("← All lines").clicked() {
            self.open_line = None;
            return;
        }
        ui.heading(
            RichText::new(format!("{:?} {}", route.kind, route.name)).color(base_color(route)),
        );
        ui.label(&route.long_name);
        ui.weak(&route.operator);
        if !self.visible[r] && ui.button("Show on map").clicked() {
            self.visible[r] = true;
            self.changed = true;
        }

        if route.patterns.is_empty() {
            ui.label("No trips in the feed for this line.");
            return;
        }
        self.pattern = self.pattern.min(route.patterns.len() - 1);

        let title = |p: &Pattern| {
            let end = p
                .stops
                .last()
                .map_or("?", |&s| data.stops[s as usize].name.as_str());
            let towards = if p.headsign.is_empty() {
                end
            } else {
                &p.headsign
            };
            format!(
                "→ {towards} ({} stops, {} trips)",
                p.stops.len(),
                p.trips.len()
            )
        };
        ComboBox::from_id_salt("pattern")
            .width(ui.available_width() - 16.0)
            .truncate()
            .selected_text(title(&route.patterns[self.pattern]))
            .show_ui(ui, |ui| {
                for (i, p) in route.patterns.iter().enumerate() {
                    ui.selectable_value(&mut self.pattern, i, title(p));
                }
            });

        let pattern = &route.patterns[self.pattern];
        let (today, seconds) = now();
        let starts = starts_today(data, r, pattern.direction, today);
        let km = pattern_km(data, r, pattern);
        let minutes = pattern.offsets.last().copied().unwrap_or(0) / 60;

        Grid::new("facts")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                let mut row = |name: &str, value: String| {
                    ui.label(name);
                    ui.strong(value);
                    ui.end_row();
                };
                row("Stops", pattern.stops.len().to_string());
                row("Length", format!("{km:.1} km"));
                row("Scheduled time", format!("{minutes} min"));
                if minutes > 0 {
                    row(
                        "Average speed",
                        format!("{:.1} km/h", km * 60.0 / f64::from(minutes)),
                    );
                }
                if pattern.stops.len() > 1 {
                    let gap = km * 1000.0 / (pattern.stops.len() - 1) as f64;
                    row("Between stops", format!("{gap:.0} m"));
                }
                row("Trips today, this way", starts.len().to_string());
                if let (Some(&first), Some(&last)) = (starts.first(), starts.last()) {
                    row(
                        "First / last",
                        format!("{} / {}", clock(first), clock(last)),
                    );
                    if starts.len() > 1 {
                        let every = (last - first) / (starts.len() as u32 - 1) / 60;
                        row("On average every", format!("{every} min"));
                    }
                    let next = starts.iter().find(|&&s| s >= seconds);
                    row(
                        "Next start",
                        next.map_or("none today".into(), |&s| clock(s)),
                    );
                }
                row("Route variants", route.patterns.len().to_string());
            });

        // trips per hour of the day, as little bars
        ui.collapsing("Trips per hour", |ui| {
            let mut hours = [0usize; 24];
            for &s in &starts {
                hours[(s / 3600 % 24) as usize] += 1;
            }
            for (hour, count) in hours.iter().enumerate().filter(|(_, c)| **c > 0) {
                ui.monospace(format!(
                    "{hour:02}  {} {count}",
                    "|".repeat((*count).min(30))
                ));
            }
        });

        ui.separator();
        ui.strong("Stops in order");
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (i, (&s, offset)) in pattern.stops.iter().zip(&pattern.offsets).enumerate() {
                let stop = &data.stops[s as usize];
                let text = format!("{:>2}. {}  +{} min", i + 1, stop.name, offset / 60);
                let others = stop.routes.len().saturating_sub(1);
                let hint = format!("Stop {} · {others} other lines. Click to find it.", stop.id);
                if ui
                    .add(Button::new(text).frame(false))
                    .on_hover_text(hint)
                    .clicked()
                {
                    self.focus_stop(data, s as usize);
                }
            }
        });
    }

    fn stop_list(&mut self, ui: &mut Ui, data: &MapData) {
        ui.add(
            TextEdit::singleline(&mut self.stop_search)
                .hint_text("Stop name or ID")
                .desired_width(f32::INFINITY),
        );
        let term = self.stop_search.trim().to_lowercase();
        let found: Vec<usize> = self
            .stop_order
            .iter()
            .filter(|(s, name)| name.contains(&term) || data.stops[*s].id == term)
            .map(|&(s, _)| s)
            .collect();
        ui.label(format!("{} stops", found.len()));
        ui.separator();

        let height = ui.spacing().interact_size.y;
        ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, height, found.len(), |ui, rows| {
                for &s in &found[rows] {
                    let stop = &data.stops[s];
                    let text = format!("{}  ({} lines)", stop.name, stop.routes.len());
                    if ui.add(Button::new(text).frame(false).truncate()).clicked() {
                        self.focus_stop(data, s);
                    }
                }
            });
    }

    fn stop_page(&mut self, ui: &mut Ui, data: &MapData, s: usize) {
        let stop = &data.stops[s];
        if ui.button("← All stops").clicked() {
            self.open_stop = None;
            return;
        }
        ui.heading(&stop.name);
        ui.label(format!("Stop ID {}", stop.id));
        ui.weak(format!("{:.5}, {:.5}", stop.pos.1, stop.pos.0));
        if ui.button("Center map here").clicked() {
            self.focus_stop(data, s);
        }

        ui.separator();
        ui.strong(format!("Lines here ({})", stop.routes.len()));
        ui.horizontal_wrapped(|ui| {
            for &r in &stop.routes {
                let route = &data.routes[r as usize];
                let name = RichText::new(&route.name).strong().color(base_color(route));
                if ui.button(name).clicked() {
                    self.focus_line(data, r as usize);
                }
            }
        });

        let (_, seconds) = now();
        if (self.departures.0, self.departures.1) != (s, seconds / 60) {
            self.departures = (s, seconds / 60, departures(data, s));
        }

        ui.separator();
        ui.strong("Next departures (timetable, not live)");
        if self.departures.2.is_empty() {
            ui.label("Nothing more today.");
        }
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for departure in &self.departures.2 {
                let route = &data.routes[departure.route];
                ui.horizontal(|ui| {
                    ui.monospace(clock(departure.at));
                    ui.colored_label(base_color(route), &route.name);
                    ui.label(format!(
                        "in {} min → {}",
                        departure.at.saturating_sub(seconds) / 60,
                        departure.towards
                    ));
                });
            }
        });
    }

    fn network_page(&mut self, ui: &mut Ui, data: &MapData) {
        let count = |kind| data.routes.iter().filter(|r| r.kind == kind).count();
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            Grid::new("totals")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    let mut row = |name: &str, value: String| {
                        ui.label(name);
                        ui.strong(value);
                        ui.end_row();
                    };
                    row("Lines", data.routes.len().to_string());
                    row("Bus", count(Kind::Bus).to_string());
                    row("Tram", count(Kind::Tram).to_string());
                    row("Metro", count(Kind::Metro).to_string());
                    row("Other", count(Kind::Other).to_string());
                    row(
                        "Extraurban",
                        data.routes
                            .iter()
                            .filter(|r| r.extraurban)
                            .count()
                            .to_string(),
                    );
                    row(
                        "Stops in use",
                        data.stops
                            .iter()
                            .filter(|s| !s.routes.is_empty())
                            .count()
                            .to_string(),
                    );
                    row(
                        "Trips today",
                        self.summaries
                            .iter()
                            .map(|s| s.trips_today)
                            .sum::<usize>()
                            .to_string(),
                    );
                    row(
                        "Total line length",
                        format!(
                            "{:.0} km (one way)",
                            self.summaries.iter().map(|s| s.km).sum::<f64>()
                        ),
                    );
                });

            let tops: [(&str, fn(&Summary) -> f64, &str); 3] = [
                ("Longest lines", |s| s.km, "km"),
                ("Most stops", |s| s.stops as f64, "stops"),
                ("Most trips today", |s| s.trips_today as f64, "trips"),
            ];
            for (title, value, unit) in tops {
                ui.separator();
                ui.strong(title);
                let mut order: Vec<usize> = (0..data.routes.len()).collect();
                order.sort_by(|&a, &b| {
                    value(&self.summaries[b]).total_cmp(&value(&self.summaries[a]))
                });
                for r in order.into_iter().take(10) {
                    let text = format!(
                        "{}  ·  {:.0} {unit}",
                        data.routes[r].name,
                        value(&self.summaries[r])
                    );
                    if ui.add(Button::new(text).frame(false)).clicked() {
                        self.focus_line(data, r);
                    }
                }
            }

            ui.separator();
            ui.strong("Stops with most lines");
            let mut order: Vec<usize> = (0..data.stops.len()).collect();
            order.sort_by_key(|&s| std::cmp::Reverse(data.stops[s].routes.len()));
            for s in order.into_iter().take(10) {
                let stop = &data.stops[s];
                let text = format!("{}  ·  {} lines", stop.name, stop.routes.len());
                if ui.add(Button::new(text).frame(false)).clicked() {
                    self.show_stop(s);
                    self.focus_stop(data, s);
                }
            }
        });
    }
}
