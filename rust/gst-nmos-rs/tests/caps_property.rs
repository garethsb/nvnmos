// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The `caps` property constrains the real inner chain once it is in place,
//! except on an unconstrained `nmossrc`, where it is a hint.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Once;
use std::time::{Duration, Instant};

use common::{DaemonGuard, init, mxl_runtime_skip_reason, nic_ip, nvnmosd_skip_reason};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use test_skip::skip;

const UYVP_CAPS: &str = "video/x-raw,format=UYVP,width=192,height=4,framerate=25/1";
const V210_CAPS: &str = "video/x-raw,format=v210,width=192,height=4,framerate=25/1";

/// Budget for a bus message that the element under test posts as soon as
/// data reaches the refusing element. An error-detection limit, not a wait
/// for readiness.
const BUS_BUDGET: gst::ClockTime = gst::ClockTime::from_seconds(10);

const MXL_DOMAIN_ID: &str = "11111111-2222-4333-8444-555555555555";
const MXL_FLOW_ID: &str = "c0ffee00-0000-4000-8000-000000000001";

fn socket(prefix: &str) -> PathBuf {
    let path = tempfile::Builder::new()
        .prefix(prefix)
        .suffix(".sock")
        .tempfile_in(std::env::temp_dir())
        .expect("temp socket")
        .into_temp_path();
    path.keep().expect("keep socket path")
}

/// `description` as a pipeline. A description with a single element parses
/// to that element, which goes into a new pipeline.
fn pipeline(description: &str) -> gst::Pipeline {
    let element = gst::parse::launch(description).expect("parse pipeline");
    element
        .clone()
        .downcast::<gst::Pipeline>()
        .unwrap_or_else(|_| {
            let pipeline = gst::Pipeline::new();
            pipeline.add(&element).expect("add element");
            pipeline
        })
}

fn caps(description: &str) -> gst::Caps {
    description.parse().expect("caps")
}

fn missing_factories(names: &[&str]) -> Option<String> {
    let missing: Vec<&str> = names
        .iter()
        .filter(|n| gst::ElementFactory::find(n).is_none())
        .copied()
        .collect();
    (!missing.is_empty()).then(|| format!("missing element factories: {missing:?}"))
}

fn stop(pipeline: &gst::Pipeline) {
    pipeline
        .set_state(gst::State::Null)
        .expect("pipeline to NULL");
}

fn reach_ready(pipeline: &gst::Pipeline) {
    if let Err(err) = pipeline.set_state(gst::State::Ready) {
        let msg = pipeline
            .bus()
            .expect("bus")
            .timed_pop_filtered(gst::ClockTime::ZERO, &[gst::MessageType::Error]);
        panic!("NULL→READY failed: {err:?}: {msg:?}");
    }
}

/// The ERROR that a failed NULL→READY posts, as its debug string.
fn ready_error_debug(pipeline: &gst::Pipeline) -> String {
    let result = pipeline.set_state(gst::State::Ready);
    let msg = pipeline
        .bus()
        .expect("bus")
        .timed_pop_filtered(gst::ClockTime::from_seconds(5), &[gst::MessageType::Error]);
    let _ = pipeline.set_state(gst::State::Null);
    assert!(result.is_err(), "NULL→READY must fail");
    let msg = msg.expect("ERROR message on the bus");
    let gst::MessageView::Error(err) = msg.view() else {
        unreachable!();
    };
    format!(
        "{}: {}",
        err.error(),
        err.debug().map(|d| d.to_string()).unwrap_or_default()
    )
}

fn assert_par(caps: &gst::Caps, par: gst::Fraction) {
    assert!(!caps.is_empty(), "caps query returned empty caps");
    for s in caps.iter() {
        assert_eq!(
            s.get::<gst::Fraction>("pixel-aspect-ratio").ok(),
            Some(par),
            "caps: {caps}"
        );
    }
}

fn ephemeral_http_port() -> u16 {
    let listener = TcpListener::bind("0.0.0.0:0").expect("bind ephemeral");
    listener.local_addr().expect("addr").port()
}

/// IS-05 PATCH of a Receiver's `/staged` endpoint that activates `sdp` immediately.
fn patch_receiver_immediate(http_port: u16, receiver_id: &str, sdp: &str) {
    let path = format!("/x-nmos/connection/v1.1/single/receivers/{receiver_id}/staged");
    let body = serde_json::json!({
        "master_enable": true,
        "activation": { "mode": "activate_immediate" },
        "transport_file": { "type": "application/sdp", "data": sdp },
    })
    .to_string();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut stream = loop {
        match TcpStream::connect(("127.0.0.1", http_port)) {
            Ok(s) => break s,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "IS-05 HTTP port {http_port} never accepted connections: {e}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "PATCH {path} HTTP/1.1\r\nHost: 127.0.0.1:{http_port}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write PATCH");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read PATCH");
    assert!(
        resp.starts_with("HTTP/1.1 2") || resp.starts_with("HTTP/1.0 2"),
        "IS-05 activation failed: {resp}"
    );
}

fn uyvp_sdp(nic: &str, port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 0 IN IP4 {nic}\r\n\
         s=video\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP 96\r\n\
         c=IN IP4 {nic}\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; width=192; height=4; exactframerate=25; depth=10; \
         TCS=SDR; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN\r\n\
         a=mediaclk:direct=0\r\n\
         a=ts-refclk:localmac=00-00-00-00-00-00\r\n"
    )
}

fn anc_sdp(nic: &str, port: u16, exactframerate: u32) -> String {
    format!(
        "v=0\r\n\
         o=- 1 0 IN IP4 {nic}\r\n\
         s=anc\r\n\
         t=0 0\r\n\
         m=video {port} RTP/AVP 100\r\n\
         c=IN IP4 {nic}\r\n\
         a=rtpmap:100 smpte291/90000\r\n\
         a=fmtp:100 exactframerate={exactframerate}\r\n\
         a=mediaclk:direct=0\r\n\
         a=ts-refclk:localmac=00-00-00-00-00-00\r\n"
    )
}

/// `nmossink` on RTP/UDP: the real chain holds the `caps` property's
/// `pixel-aspect-ratio`, which the SDP cannot carry.
#[test]
fn nmossink_udp_real_chain_holds_caps_property() {
    init();
    if let Some(why) =
        nvnmosd_skip_reason().or_else(|| missing_factories(&["nmossink", "rtpvrawpay", "udpsink"]))
    {
        skip!(why);
    }
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_sink_udp_"));
    let pipeline = pipeline(&format!(
        "nmossink name=sink daemon-uri=\"{}\" node-seed=caps-property-sink-udp \
         sender-name=video source-ip={} destination-ip=233.252.0.2 destination-port=5060 \
         auto-activate=true caps=\"{UYVP_CAPS},pixel-aspect-ratio=1/1\"",
        daemon.uri(),
        nic_ip()
    ));
    let sink = pipeline.by_name("sink").expect("nmossink");
    reach_ready(&pipeline);
    assert!(
        sink.property::<bool>("active"),
        "real chain after NULL→READY"
    );

    let pad = sink.static_pad("sink").expect("sink pad");
    assert_par(&pad.query_caps(None), gst::Fraction::new(1, 1));
    assert!(
        !pad.query_accept_caps(&caps(&format!("{UYVP_CAPS},pixel-aspect-ratio=4/3"))),
        "real chain must refuse a pixel-aspect-ratio the caps property excludes"
    );
    stop(&pipeline);
}

/// Constrained `nmossrc` on RTP/UDP: `rtpsmpte291depay` outputs packet
/// alignment, so a `caps` property that asks for frame alignment fails when
/// the real chain is built.
#[test]
fn nmossrc_udp_st2038_frame_alignment_fails_at_ready() {
    init();
    if let Some(why) = nvnmosd_skip_reason()
        .or_else(|| missing_factories(&["nmossrc", "udpsrc", "rtpsmpte291depay", "fakesink"]))
    {
        skip!(why);
    }
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_src_anc_"));
    let nic = nic_ip();
    let pipeline = pipeline(&format!(
        "nmossrc name=src daemon-uri=\"{}\" transport=udp node-seed=caps-property-src-anc \
         receiver-name=anc interface-ip={nic} auto-activate=true \
         caps=\"meta/x-st-2038,alignment=frame,framerate=30/1\" ! fakesink",
        daemon.uri()
    ));
    pipeline
        .by_name("src")
        .expect("nmossrc")
        .set_property("transport-file", anc_sdp(&nic, 5062, 30));
    let debug = ready_error_debug(&pipeline);
    assert!(
        debug.contains("nmossrc-capsfilter"),
        "error must name the failed link: {debug}"
    );
}

/// Constrained `nmossrc` on RTP/UDP with V1 `rtpvrawdepay`, which outputs
/// `pixel-aspect-ratio=1/1`: a `caps` property with `4/3` fails to negotiate
/// when data arrives, and `nmossrc` posts a WARNING.
#[test]
fn nmossrc_udp_refused_pixel_aspect_ratio_posts_warning() {
    init();
    if let Some(why) = nvnmosd_skip_reason().or_else(|| {
        missing_factories(&[
            "nmossrc",
            "udpsrc",
            "rtpvrawdepay",
            "videotestsrc",
            "rtpvrawpay",
            "udpsink",
            "fakesink",
        ])
    }) {
        skip!(why);
    }
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_src_par_"));
    let nic = nic_ip();
    let port = 5064;
    let receiver = pipeline(&format!(
        "nmossrc name=src daemon-uri=\"{}\" transport=udp node-seed=caps-property-src-par \
         receiver-name=video interface-ip={nic} auto-activate=true \
         caps=\"{UYVP_CAPS},pixel-aspect-ratio=4/3\" ! fakesink",
        daemon.uri()
    ));
    receiver
        .by_name("src")
        .expect("nmossrc")
        .set_property("transport-file", uyvp_sdp(&nic, port));
    let sender = pipeline(&format!(
        "videotestsrc is-live=true ! {UYVP_CAPS} ! rtpvrawpay pt=96 \
         ! udpsink host={nic} port={port} sync=false"
    ));
    receiver
        .set_state(gst::State::Playing)
        .expect("receiver to PLAYING");
    sender
        .set_state(gst::State::Playing)
        .expect("sender to PLAYING");

    let bus = receiver.bus().expect("bus");
    let deadline = Instant::now() + Duration::from(BUS_BUDGET);
    let mut warnings = Vec::new();
    let found = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let Some(msg) = bus.timed_pop_filtered(
            gst::ClockTime::try_from(left).expect("budget"),
            &[gst::MessageType::Warning],
        ) else {
            break false;
        };
        let gst::MessageView::Warning(w) = msg.view() else {
            unreachable!();
        };
        let from_src = msg.src().is_some_and(|s| s.name() == "src");
        let debug = w.debug().map(|d| d.to_string()).unwrap_or_default();
        if from_src && debug.contains("not-negotiated") {
            break true;
        }
        warnings.push(format!(
            "{:?}: {} ({debug})",
            msg.src().map(|s| s.path_string()),
            w.error()
        ));
    };
    stop(&sender);
    stop(&receiver);
    assert!(
        found,
        "no not-negotiated WARNING from nmossrc; other warnings: {warnings:?}"
    );
}

/// Register `avsyncvideotestsrc` (from the `gst-avsynctest-rs` library crate,
/// not a plugin on `GST_PLUGIN_PATH`) once per process.
fn register_sources() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        gst::Element::register(
            None,
            "avsyncvideotestsrc",
            gst::Rank::NONE,
            gstavsynctest::videosrc::AvSyncVideoTestSrc::static_type(),
        )
        .unwrap();
    });
}

/// Unconstrained `nmossrc`: the `caps` property is a hint, so an IS-05
/// activation with another frame rate still carries data.
#[test]
fn nmossrc_unconstrained_caps_property_is_a_hint() {
    init();
    register_sources();
    if let Some(why) = nvnmosd_skip_reason().or_else(|| {
        missing_factories(&[
            "nmossrc",
            "udpsrc",
            "rtpsmpte291depay",
            "appsink",
            "avsyncvideotestsrc",
            "st2038extractor",
            "queue",
            "rtpsmpte291pay",
            "udpsink",
            "fakesink",
        ])
    }) {
        skip!(why);
    }
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_src_hint_"));
    let nic = nic_ip();
    let port = 5066;
    let http_port = ephemeral_http_port();
    let receiver = pipeline(&format!(
        "nmossrc name=src daemon-uri=\"{}\" transport=udp node-seed=caps-property-src-hint \
         http-port={http_port} receiver-name=anc interface-ip={nic} \
         receiver-caps-mode=unconstrained caps=\"meta/x-st-2038,framerate=25/1\" \
         ! appsink name=out sync=false",
        daemon.uri()
    ));
    let src = receiver.by_name("src").expect("nmossrc");
    let out = receiver
        .by_name("out")
        .expect("appsink")
        .downcast::<gst_app::AppSink>()
        .expect("appsink");
    receiver
        .set_state(gst::State::Playing)
        .expect("receiver to PLAYING");
    let receiver_id = src.property::<String>("receiver-id");
    assert!(!receiver_id.is_empty(), "receiver registered at NULL→READY");

    let sender = pipeline(&format!(
        "avsyncvideotestsrc is-live=true width=192 height=4 framerate=30/1 \
           ! {UYVP_CAPS_30} \
           ! st2038extractor name=ext remove-ancillary-meta=true \
         ext.src ! queue ! fakesink \
         ext.st2038 ! queue ! rtpsmpte291pay pt=100 ! udpsink host={nic} port={port} sync=false",
        UYVP_CAPS_30 = UYVP_CAPS.replace("25/1", "30/1"),
    ));
    sender
        .set_state(gst::State::Playing)
        .expect("sender to PLAYING");
    patch_receiver_immediate(http_port, &receiver_id, &anc_sdp(&nic, port, 30));

    let sample = out.try_pull_sample(BUS_BUDGET);
    stop(&sender);
    stop(&receiver);
    let sample = sample.expect("ST 2038 data after the IS-05 activation");
    assert!(sample.buffer().is_some_and(|b| b.size() > 0));
}

/// Per-test MXL Domain under `/dev/shm`, removed on drop. Mirrors the gst-mxl-rs
/// domain guard and adds a BCP-007-03 `domain_def.json` so the `mxl-domain-id`
/// cross-check in `nmossink`/`nmossrc` passes.
struct TestDomainGuard {
    dir: PathBuf,
}

impl TestDomainGuard {
    fn new(test: &str) -> Self {
        let pid = std::process::id();
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock pre-epoch")
            .as_nanos();
        let dir = PathBuf::from(format!(
            "/dev/shm/nvnmos_caps_property_{test}_{pid}_{now_nanos}"
        ));
        std::fs::create_dir_all(&dir)
            .unwrap_or_else(|e| panic!("create test domain `{}`: {e}", dir.display()));
        let domain_def = serde_json::json!({
            "id": MXL_DOMAIN_ID,
            "label": format!("nvnmos caps property test {test}"),
        });
        std::fs::write(
            dir.join("domain_def.json"),
            serde_json::to_string_pretty(&domain_def).expect("serialise domain_def"),
        )
        .unwrap_or_else(|e| panic!("write domain_def.json: {e}"));
        Self { dir }
    }

    fn path(&self) -> &str {
        self.dir.to_str().expect("ASCII domain path")
    }
}

impl Drop for TestDomainGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn mxl_skip_reason(factories: &[&str]) -> Option<String> {
    mxl_runtime_skip_reason()
        .or_else(nvnmosd_skip_reason)
        .or_else(|| missing_factories(factories))
}

fn mxl_props(domain: &TestDomainGuard) -> String {
    format!(
        "transport=mxl mxl-domain-id={MXL_DOMAIN_ID} mxl-domain-path={} mxl-flow-id={MXL_FLOW_ID}",
        domain.path()
    )
}

/// MXL: a supplied flow definition whose shape differs from the `caps`
/// property fails at NULL→READY.
#[test]
fn mxl_transport_file_that_differs_from_caps_fails_at_ready() {
    init();
    if let Some(why) = mxl_skip_reason(&["nmossink", "mxlsink", "fakesrc"]) {
        skip!(why);
    }
    let domain = TestDomainGuard::new("mismatch");
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_mxl_mismatch_"));
    let flow_def = serde_json::json!({
        "id": MXL_FLOW_ID,
        "format": "urn:x-nmos:format:video",
        "label": "video",
        "description": "",
        "tags": {
            "urn:x-nvnmos:tag:name": ["video"],
            "urn:x-nvnmos:tag:mxl-domain-id": [MXL_DOMAIN_ID],
        },
        "parents": [],
        "media_type": "video/v210",
        "grain_rate": { "numerator": 25, "denominator": 1 },
        "frame_width": 384,
        "frame_height": 4,
        "colorspace": "BT709",
        "components": [
            { "name": "Y", "width": 384, "height": 4, "bit_depth": 10 },
            { "name": "Cb", "width": 192, "height": 4, "bit_depth": 10 },
            { "name": "Cr", "width": 192, "height": 4, "bit_depth": 10 },
        ],
    })
    .to_string();
    let pipeline = pipeline(&format!(
        "fakesrc ! nmossink name=sink daemon-uri=\"{}\" node-seed=caps-property-mxl-mismatch \
         sender-name=video {} caps=\"{V210_CAPS}\"",
        daemon.uri(),
        mxl_props(&domain)
    ));
    pipeline
        .by_name("sink")
        .expect("nmossink")
        .set_property("transport-file", flow_def);
    let debug = ready_error_debug(&pipeline);
    assert!(
        debug.contains("192") && debug.contains("384"),
        "error must name both shapes: {debug}"
    );
}

/// MXL: `mxlsrc` produces system memory, so a constrained `nmossrc` whose
/// `caps` property asks for `memory:NVMM` fails when the real chain is built.
#[test]
fn mxl_nmossrc_nvmm_caps_fails_at_ready() {
    init();
    if let Some(why) = mxl_skip_reason(&["nmossrc", "mxlsrc", "fakesink"]) {
        skip!(why);
    }
    let domain = TestDomainGuard::new("nvmm");
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_mxl_nvmm_"));
    let pipeline = pipeline(&format!(
        "nmossrc daemon-uri=\"{}\" node-seed=caps-property-mxl-nvmm receiver-name=video {} \
         auto-activate=true caps=\"{}\" ! fakesink",
        daemon.uri(),
        mxl_props(&domain),
        V210_CAPS.replace("video/x-raw", "video/x-raw(memory:NVMM)")
    ));
    let debug = ready_error_debug(&pipeline);
    assert!(
        debug.contains("nmossrc-capsfilter"),
        "error must name the failed link: {debug}"
    );
}

/// MXL: the real `nmossink` chain holds the `caps` property's
/// `pixel-aspect-ratio`, which the flow definition cannot carry.
#[test]
fn mxl_nmossink_real_chain_holds_caps_property() {
    init();
    if let Some(why) = mxl_skip_reason(&["nmossink", "mxlsink"]) {
        skip!(why);
    }
    let domain = TestDomainGuard::new("par");
    let daemon = DaemonGuard::new(socket("nvnmos_caps_property_mxl_par_"));
    let pipeline = pipeline(&format!(
        "nmossink name=sink daemon-uri=\"{}\" node-seed=caps-property-mxl-par \
         sender-name=video {} auto-activate=true caps=\"{V210_CAPS},pixel-aspect-ratio=1/1\"",
        daemon.uri(),
        mxl_props(&domain)
    ));
    let sink = pipeline.by_name("sink").expect("nmossink");
    reach_ready(&pipeline);
    assert!(
        sink.property::<bool>("active"),
        "real chain after NULL→READY"
    );
    let pad = sink.static_pad("sink").expect("sink pad");
    assert!(
        !pad.query_accept_caps(&caps(&format!("{V210_CAPS},pixel-aspect-ratio=4/3"))),
        "real chain must refuse a pixel-aspect-ratio the caps property excludes"
    );
    stop(&pipeline);
}
