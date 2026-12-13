use std::{collections::HashMap, fmt, sync::Arc};

use crate::{XmlFetcher, parse_xml};
use anyhow::Error;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct WeatherStation {
    pub station_id: String,
    pub station_name: String,
    pub state: String,
    pub iata_id: String,
    pub elevation_m: Option<f64>,
    pub latitude: String,
    pub longitude: String,
    /// The catalog lists the station as a METAR site. Only METAR sites
    /// have observations, so only they need forecasts.
    #[serde(default)]
    pub reports_metar: bool,
}
impl fmt::Display for WeatherStation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Station ID: {}, Station Name: {}, State: {}, IATA: {}, Elevation: {:?}m, Latitude: {}, Longitude: {}",
            self.station_id,
            self.station_name,
            self.state,
            self.iata_id,
            self.elevation_m,
            self.latitude,
            self.longitude
        )
    }
}

impl Station {
    /// Try to convert to WeatherStation, returning None if latitude or longitude is missing or invalid
    fn try_into_weather_station(self) -> Option<WeatherStation> {
        let latitude = self.latitude?;
        let longitude = self.longitude?;

        // Skip invalid placeholder coordinates (-99.99, -99.99)
        let lat_val: f64 = latitude.parse().ok()?;
        let lon_val: f64 = longitude.parse().ok()?;
        if !(-90.0..=90.0).contains(&lat_val) || !(-180.0..=180.0).contains(&lon_val) {
            return None;
        }

        // Parse elevation if available
        let elevation_m = self.elevation_m.and_then(|e| e.parse::<f64>().ok());
        let reports_metar = self
            .site_type
            .as_ref()
            .is_some_and(|site_type| site_type.metar.is_some());

        Some(WeatherStation {
            station_id: self.station_id,
            station_name: self.site.unwrap_or_default(),
            state: self.state.unwrap_or_default(),
            iata_id: self.iata_id.unwrap_or_default(),
            elevation_m,
            latitude,
            longitude,
            reports_metar,
        })
    }
}

impl WeatherStation {
    /// Latitude at the 2 decimal places NDFD uses; `None` if unparseable.
    pub fn get_latitude(&self) -> Option<String> {
        self.latitude
            .parse::<f64>()
            .ok()
            .map(|value| format!("{value:.2}"))
    }
    /// Longitude at the 2 decimal places NDFD uses; `None` if unparseable.
    pub fn get_longitude(&self) -> Option<String> {
        self.longitude
            .parse::<f64>()
            .ok()
            .map(|value| format!("{value:.2}"))
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct CityWeather {
    #[serde(flatten)]
    pub city_data: HashMap<String, WeatherStation>,
}

impl fmt::Display for CityWeather {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (city, station) in &self.city_data {
            writeln!(
                f,
                "City: {}, Station ID: {}, Latitude: {}, Longitude: {}",
                city, station.station_id, station.latitude, station.longitude
            )?;
        }
        Ok(())
    }
}
impl CityWeather {
    /// Only the stations the catalog lists as METAR sites. Observations
    /// come from METARs, so a forecast for any other station can never be
    /// scored; about a quarter of the US catalog (buoys and other sites
    /// without a site type) is left out.
    pub fn metar_stations(self) -> CityWeather {
        CityWeather {
            city_data: self
                .city_data
                .into_iter()
                .filter(|(_, station)| station.reports_metar)
                .collect(),
        }
    }

    pub fn get_coordinates_url(&self) -> String {
        self.get_coordinates().join("%20")
    }

    /// `lat,lon` pairs for NDFD; stations with unparseable coordinates are
    /// left out.
    pub fn get_coordinates(&self) -> Vec<String> {
        self.city_data
            .values()
            .filter_map(|station| {
                Some(format!(
                    "{},{}",
                    station.get_latitude()?,
                    station.get_longitude()?
                ))
            })
            .collect()
    }
}

pub fn split_cityweather(original: CityWeather, max_keys_per_map: usize) -> Vec<CityWeather> {
    let mut result: Vec<CityWeather> = Vec::new();
    let mut current_map = HashMap::new();
    let mut current_keys = 0;

    for (key, value) in original.city_data {
        // Check if adding the entry exceeds the maximum keys
        if current_keys + 1 > max_keys_per_map {
            // If yes, start a new map
            result.push(CityWeather {
                city_data: std::mem::take(&mut current_map),
            });
            current_keys = 0;
        }

        // Add the entry to the current map
        current_map.insert(key.clone(), value.clone());
        current_keys += 1;
    }

    // Add the last map if not empty
    if !current_map.is_empty() {
        result.push(CityWeather {
            city_data: current_map,
        });
    }

    result
}

static STATE_ABBERVIATIONS: &[&str] = &[
    "AL", "AK", "AZ", "AR", "CA", "CO", "CT", "DE", "DC", "FL", "GA", "HI", "ID", "IL", "IN", "IA",
    "KS", "KY", "LA", "ME", "MT", "NE", "NV", "NH", "NJ", "NM", "NY", "NC", "ND", "OH", "OK", "OR",
    "MD", "MA", "MI", "MN", "MS", "MO", "PA", "RI", "SC", "SD", "TN", "TX", "UT", "VT", "VA", "WA",
    "WV", "WI", "WY",
];

pub const STATION_CATALOG_URL: &str =
    "https://aviationweather.gov/data/cache/stations.cache.xml.gz";

pub struct StationCatalogEvidence {
    pub raw_xml: String,
    pub received_at: time::OffsetDateTime,
}

pub async fn get_coordinates(fetcher: Arc<XmlFetcher>) -> Result<CityWeather, Error> {
    Ok(get_coordinates_with_evidence(fetcher).await?.0)
}

/// Upper bound on US stations parsed from the upstream catalog.
const MAX_US_STATIONS: usize = 5_000;

pub async fn get_coordinates_with_evidence(
    fetcher: Arc<XmlFetcher>,
) -> Result<(CityWeather, StationCatalogEvidence), Error> {
    let raw_xml = fetcher.fetch_xml_gzip(STATION_CATALOG_URL).await?;
    let received_at = time::OffsetDateTime::now_utc();
    let converted_xml: WxStationIndex = parse_xml(&raw_xml)?;
    let weather = us_stations(converted_xml);
    if weather.city_data.len() > MAX_US_STATIONS {
        return Err(anyhow::anyhow!(
            "station catalog returned {} US stations, exceeding cap of {MAX_US_STATIONS}",
            weather.city_data.len()
        ));
    }
    Ok((
        weather,
        StationCatalogEvidence {
            raw_xml,
            received_at,
        },
    ))
}

/// Keeps stations in a US state with usable coordinates.
fn us_stations(index: WxStationIndex) -> CityWeather {
    let mut city_data: HashMap<String, WeatherStation> = HashMap::new();
    for station in index.data.station {
        if station.country.as_deref() != Some("US") {
            continue;
        }
        let Some(state) = &station.state else {
            continue;
        };
        if !STATE_ABBERVIATIONS.contains(&state.as_str()) {
            continue;
        }
        let station_id = station.station_id.clone();
        if let Some(weather_station) = station.try_into_weather_station() {
            city_data.insert(station_id, weather_station);
        }
    }
    CityWeather { city_data }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATIONS: &str = include_str!("testdata/stations.cache.xml");

    #[test]
    fn keeps_only_us_stations_with_a_state_and_coordinates() {
        let index: WxStationIndex = parse_xml(STATIONS).unwrap();
        assert_eq!(index.data.station.len(), 3);
        assert_eq!(index.data.num_results.as_deref(), Some("9875"));
        assert_eq!(index.data_source.name, "station");
        assert!(
            index.data.station[0]
                .site_type
                .as_ref()
                .unwrap()
                .metar
                .is_some()
        );
        let weather = us_stations(index);
        assert_eq!(weather.city_data.len(), 1);
        let station = weather.city_data.get("K00U").unwrap();
        assert!(station.reports_metar);
        assert_eq!(station.state, "MT");
        assert_eq!(station.get_latitude().as_deref(), Some("45.75"));
        assert_eq!(station.elevation_m, Some(922.0));
    }

    #[test]
    fn forecasts_are_only_for_metar_sites() {
        let station = |id: &str, reports_metar| WeatherStation {
            station_id: id.into(),
            station_name: String::new(),
            state: "MT".into(),
            iata_id: String::new(),
            elevation_m: None,
            latitude: "45.7".into(),
            longitude: "-107.6".into(),
            reports_metar,
        };
        let weather = CityWeather {
            city_data: [("K00U", true), ("BUOY1", false)]
                .into_iter()
                .map(|(id, metar)| (id.to_owned(), station(id, metar)))
                .collect(),
        };
        let kept = weather.metar_stations();
        assert_eq!(kept.city_data.len(), 1);
        assert!(kept.city_data.contains_key("K00U"));
    }

    #[test]
    fn rejects_single_out_of_range_coordinate_and_formats_coordinate_lists() {
        let make_station = |lat: &str, lon: &str| Station {
            station_id: "KTEST".into(),
            latitude: Some(lat.into()),
            longitude: Some(lon.into()),
            elevation_m: None,
            site: Some("Test".into()),
            country: Some("US".into()),
            wmo_id: None,
            state: Some("CO".into()),
            faa_id: None,
            site_type: None,
            icao_id: None,
            iata_id: None,
        };

        assert!(
            make_station("91.0", "-105.0")
                .try_into_weather_station()
                .is_none()
        );
        assert!(
            make_station("40.0", "-181.0")
                .try_into_weather_station()
                .is_none()
        );
        let valid = make_station("40.126", "-105.234")
            .try_into_weather_station()
            .unwrap();
        assert_eq!(valid.get_latitude().as_deref(), Some("40.13"));
        assert_eq!(valid.get_longitude().as_deref(), Some("-105.23"));

        let mut bad_lon = valid.clone();
        bad_lon.longitude = "not-a-number".into();
        assert_eq!(bad_lon.get_longitude(), None);

        let single = CityWeather {
            city_data: [("KDEN".to_owned(), valid.clone())].into_iter().collect(),
        };
        assert_eq!(single.get_coordinates(), vec!["40.13,-105.23".to_string()]);
        assert_eq!(single.get_coordinates_url(), "40.13,-105.23");

        let mut second = valid;
        second.station_id = "KORD".into();
        second.latitude = "41.97".into();
        second.longitude = "-87.90".into();
        let multi = CityWeather {
            city_data: [
                ("KDEN".to_owned(), single.city_data["KDEN"].clone()),
                ("KORD".to_owned(), second),
                ("KBAD".to_owned(), bad_lon),
            ]
            .into_iter()
            .collect(),
        };
        let mut coords = multi.get_coordinates();
        coords.sort();
        assert_eq!(coords, vec!["40.13,-105.23", "41.97,-87.90"]);
        let url = multi.get_coordinates_url();
        let mut url_parts: Vec<_> = url.split("%20").collect();
        url_parts.sort();
        assert_eq!(url_parts, vec!["40.13,-105.23", "41.97,-87.90"]);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename = "response")]
pub struct WxStationIndex {
    #[serde(rename = "request_index")]
    request_index: String,

    #[serde(rename = "data_source")]
    data_source: DataSource,

    #[serde(rename = "request")]
    request: Request,

    #[serde(rename = "errors")]
    errors: String,

    #[serde(rename = "warnings")]
    warnings: String,

    #[serde(rename = "time_taken_ms")]
    time_taken_ms: Option<String>,

    #[serde(rename = "data")]
    data: StationData,
}

#[derive(Serialize, Deserialize)]
pub struct StationData {
    #[serde(rename = "Station")]
    station: Vec<Station>,

    #[serde(rename = "@num_results", default)]
    num_results: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Station {
    #[serde(rename = "station_id")]
    station_id: String,

    #[serde(rename = "latitude")]
    latitude: Option<String>,

    #[serde(rename = "longitude")]
    longitude: Option<String>,

    #[serde(rename = "elevation_m")]
    elevation_m: Option<String>,

    #[serde(rename = "site")]
    site: Option<String>,

    #[serde(rename = "country")]
    country: Option<String>,

    #[serde(rename = "wmo_id")]
    wmo_id: Option<String>,

    #[serde(rename = "state")]
    state: Option<String>,

    #[serde(rename = "faa_id")]
    faa_id: Option<String>,

    // site_type now contains nested METAR/TAF elements indicating available data types
    #[serde(rename = "site_type")]
    site_type: Option<SiteType>,

    #[serde(rename = "icao_id")]
    icao_id: Option<String>,

    #[serde(rename = "iata_id")]
    iata_id: Option<String>,
}

/// Represents the site_type element which can contain METAR and TAF child elements
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct SiteType {
    #[serde(rename = "METAR", default)]
    metar: Option<EmptyElement>,

    #[serde(rename = "TAF", default)]
    taf: Option<EmptyElement>,
}

/// Represents an empty XML element like <METAR/> or <TAF/>
#[derive(Clone, Serialize, Deserialize, Default)]
pub struct EmptyElement;

#[derive(Serialize, Deserialize)]
pub struct DataSource {
    #[serde(rename = "@name")]
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    #[serde(rename = "@type")]
    pub request_type: String,
}
