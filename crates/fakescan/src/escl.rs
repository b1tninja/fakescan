//! eSCL ("AirScan") scan service: the same simulated scanner as the WSD Scan Service, over plain
//! HTTP and XML.
//!
//! | Method | Path | Answer |
//! |--------|------|--------|
//! | `GET` | `/eSCL/ScannerCapabilities` | platen / ADF / duplex caps from the active profile |
//! | `GET` | `/eSCL/ScannerStatus` | `State`, `AdfState`, one `JobInfo` per issued job |
//! | `POST` | `/eSCL/ScanJobs` | `201` + `Location`; `409` settings or device state; `503` busy |
//! | `GET` | `/eSCL/ScanJobs/{uuid}/NextDocument` | `200` image; `404` done; `503` busy, retry |
//! | `DELETE` | `/eSCL/ScanJobs/{uuid}` | `200`; `404` unknown job |
//!
//! A job runs on the device's one job machine: `ScanSettings` become a scan ticket for
//! [`World::create_job`] and `NextDocument` is [`World::retrieve_image_with_peer`]. The feeder
//! stack, patterns, effects, loopback pages and the fault plan therefore act the same on eSCL as
//! on WS-Scan, and a fault is translated only at this edge (HTTP status, `ScannerStatus`,
//! `JobInfo`). Mapping table: `docs/escl.md`.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use tokio::sync::RwLock;
use tracing::{info, warn};

use crate::effects::ColorMode;
use crate::image_gen;
use crate::manager::DeviceCtx;
use crate::profile::Profile;
use crate::server::MountPrefix;
use crate::state::World;
use crate::wsd::xml::{self, Element};

/// eSCL namespace (`scan:` prefix).
pub const ESCL_NS: &str = "http://schemas.hp.com/imaging/escl/2011/05/03";
/// PWG semantic-model namespace (`pwg:` prefix).
pub const PWG_NS: &str = "http://www.pwg.org/schemas/2010/12/sm";
/// `pwg:Version` this service answers with.
pub const ESCL_VERSION: &str = "2.63";
/// Job URIs kept for `ScannerStatus` (oldest dropped first).
const MAX_JOBS: usize = 16;
/// Smallest scan region edge offered, in 1/300 inch.
const MIN_EDGE_300: u32 = 16;
const XML_CT: &str = "text/xml; charset=utf-8";

/// One job URI handed out by `POST /eSCL/ScanJobs`.
#[derive(Debug, Clone)]
pub struct EsclJob {
    /// Last path segment of the job URI (the job token's UUID).
    pub uuid: String,
    /// The [`World`] job behind it.
    pub job_id: i32,
    token: String,
    created: Instant,
    /// Images the job was created for (faces, for a duplex feeder job).
    pub images_to_transfer: u32,
    /// Images delivered by `NextDocument`.
    pub images_completed: u32,
    /// `DELETE` ended the job while it still had images: `JobCanceledByUser`.
    canceled_by_user: bool,
}

/// The eSCL job URIs one device has issued (newest last, capped).
#[derive(Debug, Clone, Default)]
pub struct EsclJobs {
    jobs: VecDeque<EsclJob>,
}

impl EsclJobs {
    fn push(&mut self, job: EsclJob) {
        self.jobs.push_back(job);
        while self.jobs.len() > MAX_JOBS {
            self.jobs.pop_front();
        }
    }

    pub fn find(&self, uuid: &str) -> Option<&EsclJob> {
        self.jobs.iter().find(|j| j.uuid == uuid)
    }

    fn find_mut(&mut self, uuid: &str) -> Option<&mut EsclJob> {
        self.jobs.iter_mut().find(|j| j.uuid == uuid)
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }
}

/// eSCL routes for one device (merged into the device router next to the WSD endpoints).
pub fn routes() -> Router<Arc<RwLock<World>>> {
    Router::new()
        .route("/eSCL/ScannerCapabilities", get(capabilities))
        .route("/eSCL/ScannerStatus", get(status))
        .route("/eSCL/ScanJobs", post(create_job))
        .route("/eSCL/ScanJobs/", post(create_job))
        .route("/eSCL/ScanJobs/{job}", delete(delete_job))
        .route("/eSCL/ScanJobs/{job}/NextDocument", get(next_document))
}

// ---- capabilities --------------------------------------------------------------------------

fn scan(name: &str) -> String {
    format!("scan:{name}")
}

fn pwg(name: &str) -> String {
    format!("pwg:{name}")
}

fn el_scan(name: &str, text: impl Into<String>) -> Element {
    Element::text_el(&scan(name), text)
}

fn el_pwg(name: &str, text: impl Into<String>) -> Element {
    Element::text_el(&pwg(name), text)
}

fn root(name: &str) -> Element {
    Element::new(&scan(name))
        .with_attr("xmlns:scan", ESCL_NS)
        .with_attr("xmlns:pwg", PWG_NS)
}

fn document(root: &Element) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{}",
        root.to_xml()
    )
}

/// 1/1000 inch (WSD units) to 1/300 inch (eSCL `ThreeHundredthsOfInches`), rounded down.
fn thou_to_300(thou: u32) -> u32 {
    thou.saturating_mul(3) / 10
}

/// 1/300 inch to 1/1000 inch, rounded to nearest.
fn from_300_to_thou(v: u32) -> u32 {
    ((u64::from(v) * 10 + 1) / 3).min(u64::from(u32::MAX)) as u32
}

/// eSCL `DocumentFormat` MIME types this profile can produce, with the WSD format behind each.
/// Profile order; one entry per MIME type. Formats eSCL has no MIME type for (dib, xps, jpeg2k)
/// are not offered.
pub fn document_formats(profile: &Profile) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    for wsd in crate::state::encodable_formats(profile) {
        let mime = match wsd.as_str() {
            "jfif" | "exif" => "image/jpeg",
            "png" => "image/png",
            "pdf-a" => "application/pdf",
            f if f.starts_with("tiff-single-") => "image/tiff",
            _ => continue,
        };
        if !out.iter().any(|(m, _)| *m == mime) {
            out.push((mime, wsd));
        }
    }
    out
}

/// eSCL `ColorMode` tokens (`RGB24`, `Grayscale8`, `BlackAndWhite1`) for this profile.
pub fn color_modes(profile: &Profile) -> Vec<&'static str> {
    let modes: Vec<ColorMode> = if profile.colors.is_empty() {
        vec![ColorMode::Rgb24, ColorMode::Gray8, ColorMode::Bw1]
    } else {
        profile.colors.iter().map(|c| ColorMode::parse(c)).collect()
    };
    let mut out = Vec::new();
    for m in modes {
        let t = m.wsd_token();
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

fn has_source(profile: &Profile, key: &str) -> bool {
    profile.sources.iter().any(|s| s.eq_ignore_ascii_case(key))
}

/// Largest sheet the ADF takes, in 1/1000 inch.
fn adf_max_thou(profile: &Profile) -> (u32, u32) {
    match profile.feeder.media_size_list() {
        Some(list) if !list.is_empty() => list
            .iter()
            .map(|m| m.dims_thou())
            .fold((0, 0), |(w, h), (mw, mh)| (w.max(mw), h.max(mh))),
        _ => (image_gen::LETTER_W_THOU, image_gen::ADF_MAX_H_THOU),
    }
}

fn input_caps(name: &str, profile: &Profile, max_thou: (u32, u32)) -> Element {
    let mut colors = Element::new(&scan("ColorModes"));
    for c in color_modes(profile) {
        colors = colors.with(el_scan("ColorMode", c));
    }
    let mut content = Element::new(&scan("ContentTypes"));
    for c in ["Photo", "Text", "TextAndPhoto"] {
        content = content.with(el_pwg("ContentType", c));
    }
    let mut formats = Element::new(&scan("DocumentFormats"));
    for (mime, _) in document_formats(profile) {
        formats = formats.with(el_pwg("DocumentFormat", mime));
    }
    for (mime, _) in document_formats(profile) {
        formats = formats.with(el_scan("DocumentFormatExt", mime));
    }
    let mut discrete = Element::new(&scan("DiscreteResolutions"));
    for dpi in &profile.dpi {
        discrete = discrete.with(
            Element::new(&scan("DiscreteResolution"))
                .with(el_scan("XResolution", dpi.to_string()))
                .with(el_scan("YResolution", dpi.to_string())),
        );
    }
    let setting = Element::new(&scan("SettingProfile"))
        .with(colors)
        .with(content)
        .with(formats)
        .with(Element::new(&scan("SupportedResolutions")).with(discrete))
        .with(Element::new(&scan("ColorSpaces")).with(el_scan("ColorSpace", "sRGB")));
    let mut intents = Element::new(&scan("SupportedIntents"));
    for i in ["Document", "TextAndGraphic", "Photo", "Preview"] {
        intents = intents.with(el_scan("Intent", i));
    }
    let max_dpi = profile.dpi.iter().copied().max().unwrap_or(300);
    let (ox, oy) = profile
        .optical
        .as_ref()
        .map(|o| (o.x_dpi, o.y_dpi))
        .unwrap_or((max_dpi, max_dpi));
    Element::new(&scan(name))
        .with(el_scan("MinWidth", MIN_EDGE_300.to_string()))
        .with(el_scan("MaxWidth", thou_to_300(max_thou.0).to_string()))
        .with(el_scan("MinHeight", MIN_EDGE_300.to_string()))
        .with(el_scan("MaxHeight", thou_to_300(max_thou.1).to_string()))
        .with(Element::new(&scan("SettingProfiles")).with(setting))
        .with(intents)
        .with(el_scan("MaxOpticalXResolution", ox.to_string()))
        .with(el_scan("MaxOpticalYResolution", oy.to_string()))
}

/// `ScannerCapabilities` document for `profile`.
pub fn capabilities_xml(profile: &Profile, device_uuid: &str, admin_uri: Option<&str>) -> String {
    let mut caps = root("ScannerCapabilities")
        .with(el_pwg("Version", ESCL_VERSION))
        .with(el_pwg(
            "MakeAndModel",
            format!("fakescan {}", profile.label),
        ))
        .with(el_pwg("SerialNumber", device_uuid.replace('-', "")))
        .with(el_scan("UUID", device_uuid));
    if let Some(uri) = admin_uri {
        caps = caps.with(el_scan("AdminURI", uri));
    }
    if has_source(profile, "glass") {
        let platen = (image_gen::LETTER_W_THOU, image_gen::LETTER_H_THOU);
        caps = caps.with(Element::new(&scan("Platen")).with(input_caps(
            "PlatenInputCaps",
            profile,
            platen,
        )));
    }
    if has_source(profile, "feeder") {
        let max = adf_max_thou(profile);
        let mut adf =
            Element::new(&scan("Adf")).with(input_caps("AdfSimplexInputCaps", profile, max));
        if profile.feeder.duplex {
            adf = adf.with(input_caps("AdfDuplexInputCaps", profile, max));
        }
        if let Some(cap) = profile.feeder.capacity {
            adf = adf.with(el_scan("FeederCapacity", cap.to_string()));
        }
        let mut opts =
            Element::new(&scan("AdfOptions")).with(el_scan("AdfOption", "DetectPaperLoaded"));
        if profile.feeder.duplex {
            opts = opts.with(el_scan("AdfOption", "Duplex"));
        }
        caps = caps.with(adf.with(opts));
    }
    document(&caps)
}

// ---- status --------------------------------------------------------------------------------

/// `pwg:State`: Down (offline / internal error), Stopped (a stop condition), Testing
/// (calibrating), Processing (a job open, busy, temporary error), else Idle.
pub fn scanner_state(w: &World) -> &'static str {
    let reason = w.not_accepting_reason().unwrap_or("");
    if w.offline() || reason.contains("InternalError") {
        "Down"
    } else if w.jam()
        || w.cover_open()
        || w.multi_feed()
        || w.interlock_open()
        || w.storage_full()
        || w.lamp_error()
    {
        "Stopped"
    } else if w.calibrating() {
        "Testing"
    } else if open_jobs(w) > 0 || w.busy() || reason.contains("TemporaryError") {
        "Processing"
    } else {
        "Idle"
    }
}

fn open_jobs(w: &World) -> usize {
    w.jobs_snapshot()
        .iter()
        .filter(|j| !j.aborted && j.pages_left > 0)
        .count()
}

fn adf_job_open(w: &World) -> bool {
    w.jobs_snapshot().iter().any(|j| {
        !j.aborted
            && j.pages_left > 0
            && (j.input_source.eq_ignore_ascii_case("ADF")
                || j.input_source.eq_ignore_ascii_case("ADFDuplex"))
    })
}

/// `scan:AdfState`, or `None` when the profile has no feeder.
pub fn adf_state(w: &World) -> Option<&'static str> {
    if !has_source(w.profile(), "feeder") {
        return None;
    }
    Some(if w.jam() {
        "ScannerAdfJam"
    } else if w.multi_feed() {
        "ScannerAdfMultipickDetected"
    } else if w.cover_open() {
        "ScannerAdfHatchOpen"
    } else if adf_job_open(w) {
        "ScannerAdfProcessing"
    } else if w.feeder_ready() || w.empty_feeder_brother() {
        // Same rule as the WSD feeder state: sticky FEED_READY and the Brother empty-feeder
        // emulation both read as loaded.
        "ScannerAdfLoaded"
    } else {
        "ScannerAdfEmpty"
    })
}

/// eSCL view of one job: (JobState, JobStateReasons, ImagesCompleted, ImagesToTransfer).
/// `None` when the device no longer knows the job (reset, profile reload).
fn job_view(w: &World, rec: &EsclJob) -> Option<(&'static str, &'static str, u32, u32)> {
    if let Some(j) = w.get_job(rec.job_id).filter(|j| j.token == rec.token) {
        let total = j.page_index + j.pages_left;
        return Some(if j.aborted {
            ("Aborted", "AbortedBySystem", j.page_index, total)
        } else if j.pages_left == 0 {
            (
                "Completed",
                completed_reason(&j.state_reason),
                j.page_index,
                total,
            )
        } else {
            ("Processing", "JobScanning", j.page_index, total)
        });
    }
    let h = w.job_history().iter().rev().find(|h| h.id == rec.job_id)?;
    let (state, reason) = match h.state.as_str() {
        "Completed" => ("Completed", completed_reason(&h.reason)),
        "Canceled" if rec.canceled_by_user => ("Canceled", "JobCanceledByUser"),
        "Canceled" => ("Canceled", "JobCanceledAtDevice"),
        _ => ("Aborted", "AbortedBySystem"),
    };
    Some((state, reason, rec.images_completed, rec.images_to_transfer))
}

fn completed_reason(wsd_reason: &str) -> &'static str {
    match wsd_reason {
        "JobCompletedWithErrors" => "JobCompletedWithErrors",
        "JobCompletedWithWarnings" => "JobCompletedWithWarnings",
        _ => "JobCompletedSuccessfully",
    }
}

fn job_path(prefix: &str, uuid: &str) -> String {
    format!("{prefix}/eSCL/ScanJobs/{uuid}")
}

/// `ScannerStatus` document (jobs newest first).
pub fn status_xml(w: &World, prefix: &str) -> String {
    let mut doc = root("ScannerStatus")
        .with(el_pwg("Version", ESCL_VERSION))
        .with(el_pwg("State", scanner_state(w)));
    if let Some(adf) = adf_state(w) {
        doc = doc.with(el_scan("AdfState", adf));
    }
    let mut jobs = Element::new(&scan("Jobs"));
    for rec in w.escl_jobs().jobs.iter().rev() {
        let Some((state, reason, done, total)) = job_view(w, rec) else {
            continue;
        };
        jobs = jobs.with(
            Element::new(&scan("JobInfo"))
                .with(el_pwg("JobUri", job_path(prefix, &rec.uuid)))
                .with(el_pwg("JobUuid", rec.uuid.clone()))
                .with(el_scan("Age", rec.created.elapsed().as_secs().to_string()))
                .with(el_pwg("ImagesCompleted", done.to_string()))
                .with(el_pwg("ImagesToTransfer", total.to_string()))
                .with(el_pwg("JobState", state))
                .with(Element::new(&pwg("JobStateReasons")).with(el_pwg("JobStateReason", reason))),
        );
    }
    document(&doc.with(jobs))
}

// ---- scan settings -------------------------------------------------------------------------

/// The parts of a `ScanSettings` request fakescan acts on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanSettings {
    /// `Platen` (default), `Feeder`, or what the client sent.
    pub input_source: String,
    pub duplex: bool,
    /// `DocumentFormatExt`, else `DocumentFormat`.
    pub document_format: Option<String>,
    pub color_mode: Option<String>,
    pub x_resolution: Option<u32>,
    pub y_resolution: Option<u32>,
    pub intent: Option<String>,
    /// (x, y, width, height) in 1/300 inch.
    pub region: Option<(u32, u32, u32, u32)>,
    pub region_units: Option<String>,
    pub region_must_honor: bool,
}

fn num(el: &Element, local: &str) -> Result<Option<u32>, String> {
    match el.find_text(local) {
        None => Ok(None),
        Some(t) => t
            .parse::<u32>()
            .map(Some)
            .map_err(|_| format!("{local} {t:?} is not a non-negative integer")),
    }
}

/// Parse a `ScanSettings` body. `Err` = not a well-formed `ScanSettings` (HTTP 400).
pub fn parse_settings(body: &str) -> Result<ScanSettings, String> {
    let doc = xml::parse(body).ok_or("ScanSettings: body is not XML")?;
    if doc.local != "ScanSettings" {
        return Err(format!("expected ScanSettings, got {}", doc.local));
    }
    let mut s = ScanSettings {
        input_source: doc.find_text("InputSource").unwrap_or("Platen").to_string(),
        duplex: doc
            .find_text("Duplex")
            .is_some_and(|d| d.eq_ignore_ascii_case("true") || d == "1"),
        document_format: doc
            .find_text("DocumentFormatExt")
            .or_else(|| doc.find_text("DocumentFormat"))
            .map(str::to_string),
        color_mode: doc.find_text("ColorMode").map(str::to_string),
        x_resolution: num(&doc, "XResolution")?,
        y_resolution: num(&doc, "YResolution")?,
        intent: doc.find_text("Intent").map(str::to_string),
        ..ScanSettings::default()
    };
    if let Some(regions) = doc.descendant("ScanRegions") {
        s.region_must_honor = regions
            .attr("MustHonor")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true") || v.trim() == "1");
        if let Some(r) = regions.descendant("ScanRegion") {
            let w = num(r, "Width")?;
            let h = num(r, "Height")?;
            if let (Some(w), Some(h)) = (w, h) {
                let x = num(r, "XOffset")?.unwrap_or(0);
                let y = num(r, "YOffset")?.unwrap_or(0);
                s.region = Some((x, y, w, h));
            }
            s.region_units = r.find_text("ContentRegionUnits").map(str::to_string);
        }
    }
    Ok(s)
}

/// WSD scan ticket fields for these settings, for [`World::create_job`]. `Err` = a value eSCL
/// can express but this device cannot take (HTTP 409).
///
/// Every value the client chose is sent `MustHonor="true"`: an eSCL device either scans what
/// was asked or refuses the job, it does not substitute. The scan region carries the client's own
/// `MustHonor`.
pub fn ticket_for(s: &ScanSettings, profile: &Profile) -> Result<String, String> {
    let source = if s.input_source.eq_ignore_ascii_case("Platen") {
        "Platen"
    } else if s.input_source.eq_ignore_ascii_case("Feeder") {
        if s.duplex {
            "ADFDuplex"
        } else {
            "ADF"
        }
    } else {
        return Err(format!("InputSource {} not supported", s.input_source));
    };
    let formats = document_formats(profile);
    let format = match s.document_format.as_deref() {
        None => formats
            .first()
            .map(|(_, f)| f.clone())
            .ok_or("profile offers no eSCL document format")?,
        Some(mime) => formats
            .iter()
            .find(|(m, _)| m.eq_ignore_ascii_case(mime.trim()))
            .map(|(_, f)| f.clone())
            .ok_or_else(|| format!("DocumentFormat {mime} not supported"))?,
    };
    let dpi = match (s.x_resolution, s.y_resolution) {
        (Some(x), Some(y)) if x != y => {
            return Err(format!("XResolution {x} != YResolution {y} not supported"));
        }
        (Some(d), _) | (None, Some(d)) => Some(d),
        (None, None) => None,
    };
    let mut media = String::new();
    if let Some(c) = &s.color_mode {
        media.push_str(&format!(
            r#"<wscn:ColorProcessing wscn:MustHonor="true">{}</wscn:ColorProcessing>"#,
            xml::esc(c)
        ));
    }
    if let Some(d) = dpi {
        media.push_str(&format!(
            r#"<wscn:Resolution wscn:MustHonor="true"><wscn:Width>{d}</wscn:Width><wscn:Height>{d}</wscn:Height></wscn:Resolution>"#
        ));
    }
    let mut region = String::new();
    if let Some((x, y, w, h)) = s.region {
        // Wrapped in InputSize below; the ticket reader finds the fields by name.
        if let Some(u) = &s.region_units {
            if !u.ends_with("ThreeHundredthsOfInches") {
                return Err(format!("ContentRegionUnits {u} not supported"));
            }
        }
        let mh = if s.region_must_honor { "true" } else { "false" };
        region = format!(
            concat!(
                r#"<wscn:InputSize><wscn:ScanRegion>"#,
                r#"<wscn:ScanRegionXOffset wscn:MustHonor="{mh}">{x}</wscn:ScanRegionXOffset>"#,
                r#"<wscn:ScanRegionYOffset wscn:MustHonor="{mh}">{y}</wscn:ScanRegionYOffset>"#,
                r#"<wscn:ScanRegionWidth wscn:MustHonor="{mh}">{w}</wscn:ScanRegionWidth>"#,
                r#"<wscn:ScanRegionHeight wscn:MustHonor="{mh}">{h}</wscn:ScanRegionHeight>"#,
                r#"</wscn:ScanRegion></wscn:InputSize>"#
            ),
            mh = mh,
            x = from_300_to_thou(x),
            y = from_300_to_thou(y),
            w = from_300_to_thou(w),
            h = from_300_to_thou(h),
        );
    }
    // Platen is one image; a feeder job runs until the tray is empty (ImagesToTransfer 0).
    let images = if source == "Platen" { 1 } else { 0 };
    Ok(format!(
        concat!(
            r#"<wscn:ScanTicket><wscn:DocumentParameters>"#,
            r#"<wscn:Format wscn:MustHonor="true">{format}</wscn:Format>"#,
            r#"<wscn:ImagesToTransfer>{images}</wscn:ImagesToTransfer>"#,
            r#"<wscn:InputSource wscn:MustHonor="true">{source}</wscn:InputSource>"#,
            r#"{region}"#,
            r#"<wscn:MediaSides><wscn:MediaFront>{media}</wscn:MediaFront></wscn:MediaSides>"#,
            r#"</wscn:DocumentParameters></wscn:ScanTicket>"#
        ),
        format = format,
        images = images,
        source = source,
        region = region,
        media = media,
    ))
}

// ---- HTTP edge -----------------------------------------------------------------------------

/// What an eSCL client is told about a World refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// `404`: no more images (job done, ended early, cancelled, timed out, unknown).
    Gone,
    /// `503` + `Retry-After`: busy or a temporary error; the same request can succeed later.
    Retry,
    /// `409`: the device cannot do this in its current state (stop condition, empty feeder,
    /// settings the profile refuses).
    Conflict,
    /// `500`: device down (offline, internal error).
    Down,
}

impl Refusal {
    pub fn status(self) -> StatusCode {
        match self {
            Refusal::Gone => StatusCode::NOT_FOUND,
            Refusal::Retry => StatusCode::SERVICE_UNAVAILABLE,
            Refusal::Conflict => StatusCode::CONFLICT,
            Refusal::Down => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// Classify a [`World`] refusal reason (the same strings the WSD layer maps to SOAP subcodes).
pub fn classify(reason: &str) -> Refusal {
    if reason.contains("NoImagesAvailable")
        || reason.contains("JobCancelled")
        || reason.contains("JobTimedOut")
        || reason.contains("not found")
    {
        Refusal::Gone
    } else if reason.contains("device busy") || reason.contains("TemporaryError") {
        Refusal::Retry
    } else if reason.contains("device offline") || reason.contains("InternalError") {
        Refusal::Down
    } else {
        Refusal::Conflict
    }
}

fn peer_of(peer: &Option<Extension<ConnectInfo<SocketAddr>>>) -> String {
    peer.as_ref()
        .map(|Extension(ConnectInfo(a))| a.to_string())
        .unwrap_or_else(|| "-".into())
}

fn probe(peer: &Option<Extension<ConnectInfo<SocketAddr>>>, ctx: &Option<Extension<DeviceCtx>>) {
    if let (Some(Extension(ConnectInfo(addr))), Some(Extension(ctx))) = (peer, ctx) {
        ctx.probe(addr.ip());
    }
}

fn prefix_of(prefix: &Option<Extension<MountPrefix>>) -> String {
    prefix
        .as_ref()
        .map(|Extension(MountPrefix(p))| p.clone())
        .unwrap_or_default()
}

fn note(w: &mut World, peer: &str, action: &str, code: StatusCode, started: Instant, detail: &str) {
    let outcome = if code.is_success() {
        "ok"
    } else if code == StatusCode::SERVICE_UNAVAILABLE {
        "retry"
    } else {
        "fault"
    };
    let ms = started.elapsed().as_millis();
    w.note_wsd(
        "escl",
        peer,
        action,
        outcome,
        ms,
        &format!("{} {detail}", code.as_u16()),
    );
}

fn xml_response(xml: String) -> Response {
    (StatusCode::OK, [(header::CONTENT_TYPE, XML_CT)], xml).into_response()
}

fn refusal_response(code: StatusCode, reason: &str) -> Response {
    let mut resp = (
        code,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{reason}\n"),
    )
        .into_response();
    if code == StatusCode::SERVICE_UNAVAILABLE {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}

/// Timed / now fault-plan entries fire on status polls, as they do on GetScannerElements.
fn tick(w: &mut World) {
    w.tick_fault_plan();
    push_conditions(w);
}

/// Hand raised / cleared conditions to a WSD subscriber of the same device, if any.
fn push_conditions(w: &mut World) {
    let changes = w.drain_pending_condition_changes();
    if !changes.is_empty() {
        let ns = crate::wsd::soap::SCAN_NS_AIRSCAN;
        crate::wsd::job_events::maybe_emit_condition_changes(w, ns, &changes);
        crate::wsd::job_events::maybe_emit_status_summary(w, ns);
    }
}

async fn capabilities(
    State(world): State<Arc<RwLock<World>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    ctx: Option<Extension<DeviceCtx>>,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    probe(&peer, &ctx);
    // The control page is per server, not per device.
    let admin = host_of(&headers).map(|h| format!("http://{h}/ui"));
    let mut w = world.write().await;
    let xml = capabilities_xml(w.profile(), &w.device_uuid().to_string(), admin.as_deref());
    note(
        &mut w,
        &peer_of(&peer),
        "ScannerCapabilities",
        StatusCode::OK,
        started,
        "",
    );
    xml_response(xml)
}

async fn status(
    State(world): State<Arc<RwLock<World>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    ctx: Option<Extension<DeviceCtx>>,
    prefix: Option<Extension<MountPrefix>>,
) -> Response {
    let started = Instant::now();
    probe(&peer, &ctx);
    let mut w = world.write().await;
    tick(&mut w);
    let xml = status_xml(&w, &prefix_of(&prefix));
    let state = scanner_state(&w);
    note(
        &mut w,
        &peer_of(&peer),
        "ScannerStatus",
        StatusCode::OK,
        started,
        state,
    );
    xml_response(xml)
}

/// `Host` header, when it is a plain `host[:port]` (no scheme, path or whitespace).
fn host_of(headers: &HeaderMap) -> Option<String> {
    let h = headers.get(header::HOST)?.to_str().ok()?.trim();
    let ok = !h.is_empty()
        && h.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']' | b'_')
        });
    ok.then(|| h.to_string())
}

fn device_id(w: &World, ctx: &Option<Extension<DeviceCtx>>) -> String {
    match ctx {
        Some(Extension(c)) => c.id.clone(),
        None => w.lab_name().unwrap_or("default").to_string(),
    }
}

async fn create_job(
    State(world): State<Arc<RwLock<World>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    ctx: Option<Extension<DeviceCtx>>,
    prefix: Option<Extension<MountPrefix>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let started = Instant::now();
    probe(&peer, &ctx);
    let peer_s = peer_of(&peer);
    let text = String::from_utf8_lossy(&body).into_owned();
    let mut w = world.write().await;
    let dev = device_id(&w, &ctx);
    let settings = match parse_settings(&text) {
        Ok(s) => s,
        Err(e) => {
            warn!(%e, "eSCL ScanJobs: bad ScanSettings");
            note(
                &mut w,
                &peer_s,
                "ScanJobs",
                StatusCode::BAD_REQUEST,
                started,
                &e,
            );
            return refusal_response(StatusCode::BAD_REQUEST, &e);
        }
    };
    let ticket = match ticket_for(&settings, w.profile()) {
        Ok(t) => t,
        Err(e) => {
            w.tickets().record(
                &dev,
                "eSCL ScanJobs",
                "refused:409".into(),
                Some(e.clone()),
                Default::default(),
                None,
                &text,
            );
            note(
                &mut w,
                &peer_s,
                "ScanJobs",
                StatusCode::CONFLICT,
                started,
                &e,
            );
            return refusal_response(StatusCode::CONFLICT, &e);
        }
    };
    let created = w.create_job(&ticket);
    // Brother empty-feeder emulation: the refusal comes late, without holding the device lock.
    if let Some(ms) = w.take_empty_feeder_refusal_ms() {
        drop(w);
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        w = world.write().await;
    }
    let parsed = crate::state::ticket_parsed(&ticket);
    let job = match created {
        Ok(j) => j,
        Err(e) => {
            let reason = e.to_string();
            let code = classify(&reason).status();
            w.tickets().record(
                &dev,
                "eSCL ScanJobs",
                format!("refused:{}", code.as_u16()),
                Some(reason.clone()),
                parsed,
                None,
                &text,
            );
            push_conditions(&mut w);
            info!(%reason, code = code.as_u16(), "eSCL ScanJobs refused");
            note(&mut w, &peer_s, "ScanJobs", code, started, &reason);
            return refusal_response(code, &reason);
        }
    };
    let uuid = job
        .token
        .strip_prefix("urn:uuid:")
        .unwrap_or(&job.token)
        .to_string();
    w.escl_jobs_mut().push(EsclJob {
        uuid: uuid.clone(),
        job_id: job.id,
        token: job.token.clone(),
        created: Instant::now(),
        images_to_transfer: job.pages_left,
        images_completed: 0,
        canceled_by_user: false,
    });
    w.tickets().record(
        &dev,
        "eSCL ScanJobs",
        "accepted".into(),
        None,
        parsed,
        Some(serde_json::json!({
            "format": job.format,
            "resolution": job.dpi,
            "color_processing": job.color.wsd_token(),
            "input_source": job.input_source,
        })),
        &text,
    );
    let path = job_path(&prefix_of(&prefix), &uuid);
    let location = match host_of(&headers) {
        Some(h) => format!("http://{h}{path}"),
        None => path,
    };
    info!(
        job_id = job.id,
        %uuid,
        source = %job.input_source,
        format = %job.format,
        dpi = job.dpi,
        images = job.pages_left,
        "eSCL ScanJobs created"
    );
    note(
        &mut w,
        &peer_s,
        "ScanJobs",
        StatusCode::CREATED,
        started,
        &format!("job {} {}", job.id, job.input_source),
    );
    let mut resp = StatusCode::CREATED.into_response();
    if let Ok(v) = HeaderValue::from_str(&location) {
        resp.headers_mut().insert(header::LOCATION, v);
    }
    resp
}

async fn next_document(
    State(world): State<Arc<RwLock<World>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    ctx: Option<Extension<DeviceCtx>>,
    Path(job): Path<String>,
) -> Response {
    let started = Instant::now();
    probe(&peer, &ctx);
    let peer_s = peer_of(&peer);
    let mut w = world.write().await;
    let Some(rec) = w.escl_jobs().find(&job).cloned() else {
        note(
            &mut w,
            &peer_s,
            "NextDocument",
            StatusCode::NOT_FOUND,
            started,
            "unknown job",
        );
        return refusal_response(StatusCode::NOT_FOUND, "unknown job");
    };
    let page_before = w
        .get_job(rec.job_id)
        .filter(|j| j.token == rec.token)
        .map(|j| j.page_index);
    let Some(page_before) = page_before else {
        let why = format!("job {} has no more images", rec.job_id);
        note(
            &mut w,
            &peer_s,
            "NextDocument",
            StatusCode::NOT_FOUND,
            started,
            &why,
        );
        return refusal_response(StatusCode::NOT_FOUND, &why);
    };
    let abort_planned = w.plan_abort_retrieve(page_before);
    let (job, image) =
        match w.retrieve_image_with_peer(rec.job_id, &rec.token, Some(peer_s.clone())) {
            Ok(v) => v,
            Err(e) => {
                let reason = e.to_string();
                let refusal = classify(&reason);
                if matches!(refusal, Refusal::Conflict | Refusal::Down) {
                    // The device stopped part-way: the job cannot go on, as on real hardware.
                    w.abort_job(rec.job_id, "AbortedBySystem");
                }
                push_conditions(&mut w);
                let code = refusal.status();
                info!(%reason, code = code.as_u16(), "eSCL NextDocument refused");
                note(&mut w, &peer_s, "NextDocument", code, started, &reason);
                return refusal_response(code, &reason);
            }
        };
    let cut = w.take_pending_cut();
    push_conditions(&mut w);
    if cut.is_none() {
        if let Some(r) = w.escl_jobs_mut().find_mut(&rec.uuid) {
            r.images_completed = job.page_index;
        }
    }
    let content_type = image_gen::mime_for_format(&job.format);
    let bps = w.retrieve_bps();
    let cut_at = match cut {
        Some(c) => Some(c.len(image.len())),
        None => abort_planned
            .then(|| crate::wsd::abort_cut_len(image.len(), w.abort_retrieve_bytes() as usize)),
    };
    let live = (bps > 0 || cut_at.is_some() || w.plan_has_pending())
        .then(|| w.live_cut_handle(rec.job_id));
    note(
        &mut w,
        &peer_s,
        "NextDocument",
        StatusCode::OK,
        started,
        &format!(
            "job {} page {} bytes={}{}",
            job.id,
            // A plan cut leaves the page undelivered, so it is the one after page_index.
            job.page_index + u32::from(cut.is_some()),
            image.len(),
            if cut_at.is_some() { " cut" } else { "" }
        ),
    );
    drop(w);
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&image.len().to_string()).expect("length"),
    );
    if let Some(n) = cut_at {
        warn!(cut = n, len = image.len(), "eSCL NextDocument cut mid-send");
        return (
            StatusCode::OK,
            headers,
            crate::wsd::aborted_body(image, n, bps, live),
        )
            .into_response();
    }
    if bps == 0 && live.is_none() {
        return (StatusCode::OK, headers, image).into_response();
    }
    (
        StatusCode::OK,
        headers,
        crate::wsd::throttled_body(image, bps, live),
    )
        .into_response()
}

async fn delete_job(
    State(world): State<Arc<RwLock<World>>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    ctx: Option<Extension<DeviceCtx>>,
    Path(job): Path<String>,
) -> Response {
    let started = Instant::now();
    probe(&peer, &ctx);
    let peer_s = peer_of(&peer);
    let mut w = world.write().await;
    let Some(rec) = w.escl_jobs().find(&job).cloned() else {
        note(
            &mut w,
            &peer_s,
            "DeleteJob",
            StatusCode::NOT_FOUND,
            started,
            "unknown job",
        );
        return refusal_response(StatusCode::NOT_FOUND, "unknown job");
    };
    let open = w
        .get_job(rec.job_id)
        .filter(|j| j.token == rec.token)
        .is_some_and(|j| !j.aborted && j.pages_left > 0);
    if w.get_job(rec.job_id).is_some_and(|j| j.token == rec.token) {
        let _ = w.cancel_job(rec.job_id);
    }
    if open {
        if let Some(r) = w.escl_jobs_mut().find_mut(&rec.uuid) {
            r.canceled_by_user = true;
        }
    }
    note(
        &mut w,
        &peer_s,
        "DeleteJob",
        StatusCode::OK,
        started,
        &format!(
            "job {} {}",
            rec.job_id,
            if open { "canceled" } else { "closed" }
        ),
    );
    StatusCode::OK.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn profile(id: &str) -> Profile {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../profiles");
        Profile::load(&dir, id).expect("profile")
    }

    #[test]
    fn units_round_trip() {
        assert_eq!(thou_to_300(8500), 2550);
        assert_eq!(from_300_to_thou(2550), 8500);
        assert_eq!(from_300_to_thou(3300), 11000);
        assert_eq!(thou_to_300(14000), 4200);
    }

    #[test]
    fn formats_map_to_mime() {
        let p = profile("brother-wsd");
        let f = document_formats(&p);
        assert_eq!(
            f,
            vec![
                ("image/jpeg", "jfif".to_string()),
                ("image/tiff", "tiff-single-uncompressed".to_string())
            ]
        );
    }

    #[test]
    fn duplex_profile_advertises_duplex_caps() {
        let caps = capabilities_xml(&profile("feeder-duplex30"), "u", None);
        assert!(caps.contains("<scan:AdfDuplexInputCaps>"), "{caps}");
        assert!(caps.contains("<scan:FeederCapacity>30</scan:FeederCapacity>"));
        assert!(caps.contains("<scan:AdfOption>Duplex</scan:AdfOption>"));
        let simplex = capabilities_xml(&profile("brother-wsd"), "u", None);
        assert!(!simplex.contains("AdfDuplexInputCaps"));
        assert!(simplex.contains("<scan:PlatenInputCaps>"));
    }

    #[test]
    fn settings_parse_and_ticket() {
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.63</pwg:Version>
  <scan:Intent>Document</scan:Intent>
  <pwg:ScanRegions pwg:MustHonor="false">
    <pwg:ScanRegion>
      <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
      <pwg:XOffset>0</pwg:XOffset><pwg:YOffset>0</pwg:YOffset>
      <pwg:Width>2550</pwg:Width><pwg:Height>3300</pwg:Height>
    </pwg:ScanRegion>
  </pwg:ScanRegions>
  <pwg:InputSource>Feeder</pwg:InputSource>
  <scan:Duplex>true</scan:Duplex>
  <pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>
  <scan:ColorMode>Grayscale8</scan:ColorMode>
  <scan:XResolution>200</scan:XResolution>
  <scan:YResolution>200</scan:YResolution>
</scan:ScanSettings>"#;
        let s = parse_settings(body).expect("parse");
        assert_eq!(s.input_source, "Feeder");
        assert!(s.duplex);
        assert_eq!(s.region, Some((0, 0, 2550, 3300)));
        assert!(!s.region_must_honor);
        let t = ticket_for(&s, &profile("feeder-duplex30")).expect("ticket");
        assert!(t.contains(">ADFDuplex<"), "{t}");
        assert!(t.contains(">jfif<"));
        assert!(t.contains("<wscn:ScanRegionWidth wscn:MustHonor=\"false\">8500<"));
        assert!(ticket_for(
            &ScanSettings {
                input_source: "Platen".into(),
                document_format: Some("image/bmp".into()),
                ..Default::default()
            },
            &profile("brother-wsd")
        )
        .is_err());
    }

    #[test]
    fn refusals_classify() {
        assert_eq!(
            classify("ClientErrorNoImagesAvailable: no images left on job 1"),
            Refusal::Gone
        );
        assert_eq!(
            classify("ServerErrorNotAcceptingJobs: device busy"),
            Refusal::Retry
        );
        assert_eq!(classify("ClientErrorMediaJam: MediaJam"), Refusal::Conflict);
        assert_eq!(classify("ADF selected but feeder empty"), Refusal::Conflict);
        assert_eq!(
            classify("ClientErrorJobCancelled: canceled at the device panel"),
            Refusal::Gone
        );
        assert_eq!(
            classify("ServerErrorNotAcceptingJobs: device offline"),
            Refusal::Down
        );
    }
}
