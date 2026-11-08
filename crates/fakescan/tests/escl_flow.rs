//! eSCL (AirScan) scan service end to end over a real loopback socket: capabilities, status,
//! ScanJobs / NextDocument / DELETE, and the fault plan as an eSCL client sees it.

use std::net::SocketAddr;
use std::path::PathBuf;

use fakescan::server::{serve, DeviceConfig, ServerConfig};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use uuid::Uuid;

struct Srv {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

struct Resp {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<String> {
        let want = format!("{}:", name.to_ascii_lowercase());
        self.head.lines().find_map(|l| {
            l.to_ascii_lowercase()
                .starts_with(&want)
                .then(|| l[want.len()..].trim().to_string())
        })
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

impl Srv {
    async fn start(devices: Vec<DeviceConfig>) -> Srv {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../profiles");
        let mut cfg = ServerConfig::lab(dir, "brother-wsd");
        cfg.listen = "127.0.0.1:0".parse().unwrap();
        cfg.discovery = false;
        cfg.probe_listen = false;
        cfg.instance_lock = false;
        cfg.named_pipe = false;
        cfg.ctrl_c = false;
        cfg.devices = devices;
        let (rtx, rrx) = oneshot::channel();
        let (stx, srx) = oneshot::channel();
        let task = tokio::spawn(serve(cfg, Some(rtx), Some(srx)));
        let ready = rrx.await.expect("server ready");
        Srv {
            addr: ready.local_addr,
            stop: Some(stx),
            task,
        }
    }

    async fn one(profile: &str) -> Srv {
        Srv::start(vec![DeviceConfig::new(
            "default",
            profile,
            Uuid::parse_str("00000000-0000-4000-8000-0000000000e5").unwrap(),
        )])
        .await
    }

    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.await.unwrap().unwrap();
    }

    async fn http(&self, method: &str, path: &str, ctype: &str, body: &str) -> Resp {
        let mut s = TcpStream::connect(self.addr).await.unwrap();
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n{body}",
            self.addr,
            body.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).await.unwrap();
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = raw[split + 4..].to_vec();
        assert!(
            !head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked"),
            "eSCL bodies carry Content-Length"
        );
        Resp { status, head, body }
    }

    async fn get(&self, path: &str) -> Resp {
        self.http("GET", path, "text/plain", "").await
    }

    async fn ctl(&self, path: &str, body: Value) -> Value {
        let r = self
            .http("POST", path, "application/json", &body.to_string())
            .await;
        assert_eq!(r.status, 200, "{path}: {}", r.text());
        serde_json::from_slice(&r.body).unwrap()
    }

    async fn pages(&self, n: u32) {
        self.ctl("/v1/pages", json!({ "count": n })).await;
    }

    /// POST ScanJobs; returns the response and the job path from `Location`.
    async fn create(&self, base: &str, settings: &str) -> (Resp, Option<String>) {
        let r = self
            .http(
                "POST",
                &format!("{base}/eSCL/ScanJobs"),
                "text/xml",
                settings,
            )
            .await;
        let path = r.header("location").map(|loc| {
            let pre = format!("http://{}", self.addr);
            assert!(loc.starts_with(&pre), "absolute Location: {loc}");
            loc[pre.len()..].to_string()
        });
        (r, path)
    }

    async fn status(&self) -> String {
        let r = self.get("/eSCL/ScannerStatus").await;
        assert_eq!(r.status, 200);
        r.text()
    }
}

fn settings(source: &str, extra: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<scan:ScanSettings xmlns:scan="http://schemas.hp.com/imaging/escl/2011/05/03" xmlns:pwg="http://www.pwg.org/schemas/2010/12/sm">
  <pwg:Version>2.63</pwg:Version>
  <scan:Intent>Document</scan:Intent>
  <pwg:ScanRegions pwg:MustHonor="false">
    <pwg:ScanRegion>
      <pwg:ContentRegionUnits>escl:ThreeHundredthsOfInches</pwg:ContentRegionUnits>
      <pwg:XOffset>0</pwg:XOffset>
      <pwg:YOffset>0</pwg:YOffset>
      <pwg:Width>2550</pwg:Width>
      <pwg:Height>3300</pwg:Height>
    </pwg:ScanRegion>
  </pwg:ScanRegions>
  <pwg:InputSource>{source}</pwg:InputSource>
  <scan:ColorMode>RGB24</scan:ColorMode>
  <scan:XResolution>100</scan:XResolution>
  <scan:YResolution>100</scan:YResolution>
  {extra}
</scan:ScanSettings>"#
    )
}

fn jpeg() -> &'static str {
    "<pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat><scan:DocumentFormatExt>image/jpeg</scan:DocumentFormatExt>"
}

fn is_jpeg(b: &[u8]) -> bool {
    b.starts_with(&[0xFF, 0xD8])
}

#[tokio::test]
async fn capabilities_follow_the_profile() {
    let srv = Srv::one("brother-wsd").await;
    let r = srv.get("/eSCL/ScannerCapabilities").await;
    assert_eq!(r.status, 200);
    assert!(r.header("content-type").unwrap().starts_with("text/xml"));
    let caps = r.text();
    assert!(caps.contains("<scan:PlatenInputCaps>"), "{caps}");
    assert!(caps.contains("<scan:AdfSimplexInputCaps>"));
    assert!(!caps.contains("AdfDuplexInputCaps"));
    assert!(caps.contains("<pwg:DocumentFormat>image/jpeg</pwg:DocumentFormat>"));
    assert!(caps.contains("<scan:DocumentFormatExt>image/tiff</scan:DocumentFormatExt>"));
    for dpi in [100, 200, 300] {
        assert!(caps.contains(&format!("<scan:XResolution>{dpi}</scan:XResolution>")));
    }
    for c in ["RGB24", "Grayscale8", "BlackAndWhite1"] {
        assert!(caps.contains(&format!("<scan:ColorMode>{c}</scan:ColorMode>")));
    }
    assert!(caps.contains("<scan:UUID>00000000-0000-4000-8000-0000000000e5</scan:UUID>"));
    srv.stop().await;

    let srv = Srv::one("feeder-duplex30").await;
    let caps = srv.get("/eSCL/ScannerCapabilities").await.text();
    assert!(caps.contains("<scan:AdfDuplexInputCaps>"), "{caps}");
    assert!(caps.contains("<scan:FeederCapacity>30</scan:FeederCapacity>"));
    srv.stop().await;
}

#[tokio::test]
async fn platen_job_one_page_then_404() {
    let srv = Srv::one("brother-wsd").await;
    let st = srv.status().await;
    assert!(st.contains("<pwg:State>Idle</pwg:State>"), "{st}");
    assert!(
        st.contains("<scan:AdfState>ScannerAdfEmpty</scan:AdfState>"),
        "{st}"
    );

    let (r, job) = srv.create("", &settings("Platen", jpeg())).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let job = job.expect("Location");
    assert!(job.starts_with("/eSCL/ScanJobs/"), "{job}");
    let st = srv.status().await;
    assert!(st.contains("<pwg:State>Processing</pwg:State>"), "{st}");
    assert!(
        st.contains(&format!("<pwg:JobUri>{job}</pwg:JobUri>")),
        "{st}"
    );

    let d = srv.get(&format!("{job}/NextDocument")).await;
    assert_eq!(d.status, 200);
    assert_eq!(d.header("content-type").as_deref(), Some("image/jpeg"));
    assert!(is_jpeg(&d.body));
    assert_eq!(
        d.header("content-length").unwrap(),
        d.body.len().to_string()
    );
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);

    let st = srv.status().await;
    assert!(st.contains("<pwg:State>Idle</pwg:State>"), "{st}");
    assert!(
        st.contains("<pwg:JobState>Completed</pwg:JobState>"),
        "{st}"
    );
    assert!(st.contains("JobCompletedSuccessfully"), "{st}");
    assert!(
        st.contains("<pwg:ImagesCompleted>1</pwg:ImagesCompleted>"),
        "{st}"
    );

    assert_eq!(srv.http("DELETE", &job, "text/plain", "").await.status, 200);
    assert_eq!(
        srv.http("DELETE", "/eSCL/ScanJobs/nope", "text/plain", "")
            .await
            .status,
        404
    );
    srv.stop().await;
}

#[tokio::test]
async fn feeder_job_runs_the_stack_then_404() {
    let srv = Srv::one("brother-wsd").await;
    // Empty tray: refused, AdfState says why.
    let (r, _) = srv.create("", &settings("Feeder", jpeg())).await;
    assert_eq!(r.status, 409, "{}", r.text());

    srv.pages(3).await;
    assert!(srv.status().await.contains("ScannerAdfLoaded"));
    let (r, job) = srv.create("", &settings("Feeder", jpeg())).await;
    assert_eq!(r.status, 201);
    let job = job.unwrap();
    assert!(srv.status().await.contains("ScannerAdfProcessing"));
    for _ in 0..3 {
        let d = srv.get(&format!("{job}/NextDocument")).await;
        assert_eq!(d.status, 200);
        assert!(is_jpeg(&d.body));
    }
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    let st = srv.status().await;
    assert!(st.contains("ScannerAdfEmpty"), "{st}");
    assert!(
        st.contains("<pwg:ImagesCompleted>3</pwg:ImagesCompleted>"),
        "{st}"
    );
    srv.stop().await;
}

#[tokio::test]
async fn duplex_sheet_yields_two_documents() {
    let srv = Srv::one("feeder-duplex30").await;
    srv.pages(1).await;
    let (r, job) = srv
        .create(
            "",
            &settings(
                "Feeder",
                &format!("<scan:Duplex>true</scan:Duplex>{}", jpeg()),
            ),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.text());
    let job = job.unwrap();
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    srv.stop().await;

    // A simplex-only profile refuses duplex.
    let srv = Srv::one("brother-wsd").await;
    srv.pages(1).await;
    let (r, _) = srv
        .create(
            "",
            &settings(
                "Feeder",
                &format!("<scan:Duplex>true</scan:Duplex>{}", jpeg()),
            ),
        )
        .await;
    assert_eq!(r.status, 409);
    srv.stop().await;
}

#[tokio::test]
async fn settings_the_profile_cannot_take_are_409_and_garbage_is_400() {
    let srv = Srv::one("brother-wsd").await;
    let bmp = "<pwg:DocumentFormat>image/bmp</pwg:DocumentFormat>";
    assert_eq!(srv.create("", &settings("Platen", bmp)).await.0.status, 409);
    let odd = settings("Platen", jpeg()).replace(
        "<scan:XResolution>100</scan:XResolution>",
        "<scan:XResolution>150</scan:XResolution>",
    );
    assert_eq!(srv.create("", &odd).await.0.status, 409);
    let hi = settings("Platen", jpeg()).replace(">100<", ">1200<");
    assert_eq!(srv.create("", &hi).await.0.status, 409);
    assert_eq!(
        srv.create("", &settings("Camera", jpeg())).await.0.status,
        409
    );
    assert_eq!(srv.create("", "not xml").await.0.status, 400);
    srv.stop().await;
}

#[tokio::test]
async fn jam_between_pages_aborts_the_job() {
    let srv = Srv::one("brother-wsd").await;
    srv.pages(3).await;
    srv.ctl(
        "/v1/faults/plan",
        json!({"kind": "jam", "when": {"after_pages": 1}}),
    )
    .await;
    let (_, job) = srv.create("", &settings("Feeder", jpeg())).await;
    let job = job.unwrap();
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 409);
    let st = srv.status().await;
    assert!(st.contains("<pwg:State>Stopped</pwg:State>"), "{st}");
    assert!(
        st.contains("<scan:AdfState>ScannerAdfJam</scan:AdfState>"),
        "{st}"
    );
    assert!(st.contains("<pwg:JobState>Aborted</pwg:JobState>"), "{st}");
    // The job is over: no more documents, and a new job is refused while jammed.
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    assert_eq!(
        srv.create("", &settings("Feeder", jpeg())).await.0.status,
        409
    );
    srv.stop().await;
}

#[tokio::test]
async fn cover_open_and_double_feed_map_to_adf_state() {
    let srv = Srv::one("brother-wsd").await;
    srv.pages(2).await;
    srv.ctl("/v1/fault", json!({"cover_open": true})).await;
    let st = srv.status().await;
    assert!(st.contains("ScannerAdfHatchOpen"), "{st}");
    assert!(st.contains("<pwg:State>Stopped</pwg:State>"), "{st}");
    assert_eq!(
        srv.create("", &settings("Feeder", jpeg())).await.0.status,
        409
    );
    srv.ctl(
        "/v1/fault",
        json!({"cover_open": false, "multi_feed_after_n": 1}),
    )
    .await;
    let (r, job) = srv.create("", &settings("Feeder", jpeg())).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let job = job.unwrap();
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 409);
    let st = srv.status().await;
    assert!(st.contains("ScannerAdfMultipickDetected"), "{st}");
    srv.stop().await;
}

#[tokio::test]
async fn busy_is_503_and_the_retry_succeeds() {
    let srv = Srv::one("brother-wsd").await;
    srv.ctl("/v1/fault", json!({"busy": true})).await;
    let (r, _) = srv.create("", &settings("Platen", jpeg())).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.header("retry-after").as_deref(), Some("1"));
    srv.ctl("/v1/fault", json!({"busy": false})).await;

    let (_, job) = srv.create("", &settings("Platen", jpeg())).await;
    let job = job.unwrap();
    // One transient busy on the next transfer.
    srv.ctl("/v1/faults/plan", json!({"kind": "busy", "when": "now"}))
        .await;
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 503);
    let d = srv.get(&format!("{job}/NextDocument")).await;
    assert_eq!(d.status, 200);
    assert!(is_jpeg(&d.body));
    srv.stop().await;
}

#[tokio::test]
async fn cancel_at_the_panel_ends_the_job_and_keeps_the_sheets() {
    let srv = Srv::one("brother-wsd").await;
    srv.pages(3).await;
    srv.ctl(
        "/v1/faults/plan",
        json!({"kind": "cancel", "when": {"after_pages": 1}}),
    )
    .await;
    let (_, job) = srv.create("", &settings("Feeder", jpeg())).await;
    let job = job.unwrap();
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    let st = srv.status().await;
    assert!(st.contains("<pwg:JobState>Canceled</pwg:JobState>"), "{st}");
    assert!(st.contains("JobCanceledAtDevice"), "{st}");
    srv.stop().await;
}

#[tokio::test]
async fn panel_cancel_returns_unfed_sheets() {
    let srv = Srv::one("brother-wsd").await;
    srv.pages(3).await;
    let (_, job) = srv.create("", &settings("Feeder", jpeg())).await;
    let job = job.unwrap();
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    srv.ctl("/v1/faults/plan", json!({"kind": "cancel", "when": "now"}))
        .await;
    let r = srv.get("/v1/status").await;
    let st: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(st["pages_remaining"], 2, "{st}");
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    srv.stop().await;
}

#[tokio::test]
async fn delete_mid_job_is_canceled_by_user() {
    let srv = Srv::one("brother-wsd").await;
    srv.pages(2).await;
    let (_, job) = srv.create("", &settings("Feeder", jpeg())).await;
    let job = job.unwrap();
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    assert_eq!(srv.http("DELETE", &job, "text/plain", "").await.status, 200);
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    let st = srv.status().await;
    assert!(st.contains("<pwg:JobState>Canceled</pwg:JobState>"), "{st}");
    assert!(st.contains("JobCanceledByUser"), "{st}");
    srv.stop().await;
}

#[tokio::test]
async fn prefixed_device_hands_back_prefixed_job_uris() {
    let srv = Srv::start(vec![
        DeviceConfig::new(
            "default",
            "brother-wsd",
            Uuid::parse_str("00000000-0000-4000-8000-0000000000e6").unwrap(),
        ),
        DeviceConfig::derived("glass", "glass-wsd"),
    ])
    .await;
    let (r, job) = srv.create("/d/glass", &settings("Platen", jpeg())).await;
    assert_eq!(r.status, 201, "{}", r.text());
    let job = job.unwrap();
    assert!(job.starts_with("/d/glass/eSCL/ScanJobs/"), "{job}");
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 200);
    let st = srv.get("/d/glass/eSCL/ScannerStatus").await.text();
    assert!(
        st.contains(&format!("<pwg:JobUri>{job}</pwg:JobUri>")),
        "{st}"
    );
    // The default device never saw that job.
    assert!(!srv.status().await.contains("JobInfo"));
    srv.stop().await;
}

#[tokio::test]
async fn mid_page_cut_resends_the_page() {
    let srv = Srv::one("brother-wsd").await;
    srv.pages(1).await;
    srv.ctl(
        "/v1/faults/plan",
        json!({"kind": "abort", "when": {"page": 1, "fraction": 0.5}}),
    )
    .await;
    let (_, job) = srv.create("", &settings("Feeder", jpeg())).await;
    let job = job.unwrap();
    let cut = srv.get(&format!("{job}/NextDocument")).await;
    let full: usize = cut.header("content-length").unwrap().parse().unwrap();
    assert!(cut.body.len() < full, "{} of {full}", cut.body.len());
    let d = srv.get(&format!("{job}/NextDocument")).await;
    assert_eq!(d.status, 200);
    assert_eq!(
        d.body.len().to_string(),
        d.header("content-length").unwrap()
    );
    assert_eq!(srv.get(&format!("{job}/NextDocument")).await.status, 404);
    srv.stop().await;
}
