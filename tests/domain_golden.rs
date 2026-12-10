//! Golden real-world-shaped artifact verification for `ahi-tools-signal`,
//! `ahi-tools-hdl`, and `ahi-ip`.

#[cfg(any(feature = "tools-hdl", feature = "tools-signal"))]
use std::fs;
#[cfg(any(feature = "tools-hdl", feature = "tools-signal"))]
use std::path::Path;

#[cfg(any(feature = "tools-hdl", feature = "tools-signal"))]
fn fixture_path(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/domain")
        .join(name)
}

#[cfg(feature = "tools-hdl")]
#[test]
fn golden_vcd_formats_256bit_axi_bus_in_hex_and_detects_x_propagation() {
    let vcd = fs::read_to_string(fixture_path("axi256.vcd")).expect("read axi256.vcd");
    let table = ahi_tools_hdl::waveform_sample(
        &vcd,
        &["tb.tdata".to_owned(), "tb.tvalid".to_owned()],
        0,
        None,
        Some("tb.aclk"),
        ahi_tools_hdl::Radix::Hex,
        16,
    )
    .expect("sample 256-bit AXI VCD");

    assert_eq!(table.rows.len(), 2);
    let expected_256 = format!("0xdeadbeef{}cafebabe", "0".repeat(48));
    assert_eq!(expected_256.len(), 2 + 64);
    assert_eq!(table.rows[0].values["tb.tdata"], expected_256);
    assert_eq!(table.rows[0].values["tb.tvalid"], "0x1");

    // Second rising edge injects an X bit -> detected by waveform_find.
    let xhits =
        ahi_tools_hdl::waveform_find(&vcd, "tdata", &ahi_tools_hdl::FindCondition::XOrZ, 0, 10)
            .expect("find X in tdata");
    assert_eq!(xhits.total_hits, 1);
    assert_eq!(xhits.hits[0].time, 15);
}

#[cfg(feature = "tools-hdl")]
#[test]
fn golden_yosys_cdc_distinguishes_synchronizer_from_raw_crossing() {
    let json = fs::read_to_string(fixture_path("cdc_netlist.json")).expect("read cdc_netlist.json");
    let report = ahi_tools_hdl::clock_domains(&json, None).expect("analyze clock domains");
    assert_eq!(report.module, "modem_cdc");
    assert_eq!(report.clocks.get("clk_adc"), Some(&2));
    assert_eq!(report.clocks.get("clk_sys"), Some(&2));
    assert_eq!(report.resets, vec!["rst_n"]);
    assert_eq!(report.potential_cdc_crossings.len(), 2);

    let raw = report
        .potential_cdc_crossings
        .iter()
        .find(|c| c.net == "raw_bus")
        .expect("raw_bus crossing");
    assert!(!raw.looks_like_synchronizer);

    let synced = report
        .potential_cdc_crossings
        .iter()
        .find(|c| c.net == "flag_sync")
        .expect("flag_sync crossing");
    assert!(synced.looks_like_synchronizer);
}

#[cfg(feature = "tools-hdl")]
#[test]
fn golden_svd_resolves_derived_from_peripheral_inheritance() {
    let svd = fs::read_to_string(fixture_path("stm_like.svd")).expect("read stm_like.svd");

    // Look up UART1.CTRL by inherited address 0x40002004.
    let lookup = ahi_tools_hdl::regmap_lookup(&svd, "0x40002004", 10).expect("lookup UART1.CTRL");
    assert_eq!(lookup.matches.len(), 1);
    assert_eq!(lookup.matches[0].peripheral, "UART1");
    assert_eq!(lookup.matches[0].name, "CTRL");
    assert_eq!(lookup.matches[0].address_hex, "0x40002004");

    // Decode UART1.CTRL raw register value.
    let decoded =
        ahi_tools_hdl::regmap_decode(&svd, "UART1.CTRL", "0x00001a01").expect("decode UART1.CTRL");
    assert_eq!(decoded.peripheral, "UART1");
    assert_eq!(decoded.fields[0].name, "EN");
    assert_eq!(decoded.fields[0].differs_from_reset, Some(false));
    assert_eq!(decoded.fields[1].name, "BAUD_DIV");
    assert_eq!(decoded.fields[1].value_dec, 0x1a);
    assert_eq!(decoded.fields[1].differs_from_reset, Some(true));
}

#[cfg(feature = "tools-hdl")]
#[test]
fn golden_vivado_report_extracts_timing_utilization_and_critical_warnings() {
    let text =
        fs::read_to_string(fixture_path("vivado_timing.rpt")).expect("read vivado_timing.rpt");
    let summary = ahi_tools_hdl::parse_report(&text, None).expect("parse vivado report");
    assert_eq!(summary.tool, ahi_tools_hdl::ReportTool::Vivado);
    assert_eq!(summary.wns_ns, Some(-0.25));
    assert_eq!(summary.tns_ns, Some(-1.5));
    assert_eq!(summary.whs_ns, Some(0.11));
    assert_eq!(summary.timing_met, Some(false));
    assert_eq!(summary.utilization.luts, Some(2480));
    assert_eq!(summary.utilization.ffs, Some(1720));
    assert_eq!(summary.utilization.brams, Some(8));
    assert_eq!(summary.utilization.dsps, Some(24));
    assert_eq!(summary.warnings.len(), 2);
}

#[cfg(feature = "tools-signal")]
#[test]
fn golden_hex_q15_and_pcapng_binary_round_trip() {
    let hex_bytes = fs::read(fixture_path("sample_q15.hex")).expect("read sample_q15.hex");
    let series = ahi_tools_signal::parse_capture(
        &hex_bytes,
        ahi_tools_signal::CaptureFormat::Hex,
        Some(ahi_tools_signal::HexParseOptions {
            bit_width: 16,
            frac_bits: 15,
            signed: true,
            interleaved_iq: false,
        }),
    )
    .expect("parse Q1.15 hex");
    assert_eq!(series.samples.len(), 4);
    let stats = ahi_tools_signal::compute_stats(&series, Some(0.9999)).expect("stats");
    assert_eq!(stats.saturated_count, Some(2)); // +0.99997 (0x7fff) and -1.0 (0x8000) both saturate >= 0.9999

    // Construct a standards-compliant PCAPNG buffer (SHB + IDB + EPB) and verify parsing.
    let mut ng = Vec::new();
    // Section Header Block (28 bytes)
    ng.extend_from_slice(&0x0a0d_0d0a_u32.to_le_bytes());
    ng.extend_from_slice(&28u32.to_le_bytes());
    ng.extend_from_slice(&0x1a2b_3c4d_u32.to_le_bytes());
    ng.extend_from_slice(&1u16.to_le_bytes());
    ng.extend_from_slice(&0u16.to_le_bytes());
    ng.extend_from_slice(&(-1i64).to_le_bytes());
    ng.extend_from_slice(&28u32.to_le_bytes());
    // Interface Description Block (20 bytes, Ethernet link type = 1)
    ng.extend_from_slice(&0x0000_0001_u32.to_le_bytes());
    ng.extend_from_slice(&20u32.to_le_bytes());
    ng.extend_from_slice(&1u16.to_le_bytes());
    ng.extend_from_slice(&0u16.to_le_bytes());
    ng.extend_from_slice(&65535u32.to_le_bytes());
    ng.extend_from_slice(&20u32.to_le_bytes());
    // Enhanced Packet Block (36 bytes: 28 header + 4 payload + 4 trailing len)
    ng.extend_from_slice(&0x0000_0006_u32.to_le_bytes());
    ng.extend_from_slice(&36u32.to_le_bytes());
    ng.extend_from_slice(&0u32.to_le_bytes()); // interface_id
    ng.extend_from_slice(&0u32.to_le_bytes()); // ts_hi
    ng.extend_from_slice(&1_500_000u32.to_le_bytes()); // ts_lo = 1.5s
    ng.extend_from_slice(&4u32.to_le_bytes()); // cap_len
    ng.extend_from_slice(&4u32.to_le_bytes()); // orig_len
    ng.extend_from_slice(&[0xca, 0xfe, 0xba, 0xbe]);
    ng.extend_from_slice(&36u32.to_le_bytes());

    let pcap = ahi_tools_signal::pcap_summary(&ng, 10).expect("parse pcapng");
    assert_eq!(pcap.format, "pcapng");
    assert_eq!(pcap.link_type, 1);
    assert_eq!(pcap.packet_count, 1);
    assert_eq!(pcap.packets[0].preview_hex, "cafebabe");
    assert!((pcap.packets[0].timestamp_sec - 1.5).abs() < 1e-6);
}
