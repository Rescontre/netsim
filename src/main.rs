//! netsim — standalone offline netting simulator.
//!
//! Read a CSV of transactions, run bilateral + multilateral netting
//! across a set of window sizes, and print compression statistics.
//! No server, no DB, no auth, no network. Built so an external data
//! researcher can validate the netting model against their own
//! dataset without standing up the full facilitator.
//!
//! Internal arithmetic is integer microdollars (i64). USD floats are
//! converted on input and on display only — never compared. This is
//! the same discipline the production ledger uses.
//!
//! The cycle-cancellation algorithm in `find_cycle` is copied verbatim
//! from `src/netting.rs` of the main facilitator. Keeping the two in
//! sync is a manual chore today; we'll lift to a shared crate later.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use serde::Deserialize;

// =====================================================================
// CLI
// =====================================================================

#[derive(Parser, Debug)]
#[command(
    name = "netsim",
    about = "Offline netting simulator: CSV → bilateral + multilateral netting → compression stats"
)]
struct Cli {
    /// Path to a CSV file with header `timestamp,sender,recipient,amount_usd`.
    #[arg(short, long)]
    input: PathBuf,

    /// Comma-separated window sizes (transactions per batch). Use
    /// `all` or `0` for a single batch over the full dataset.
    #[arg(short, long, default_value = "1,10,50,200,1000,all")]
    windows: String,
}

// =====================================================================
// Domain types
// =====================================================================

/// A single raw transaction read from the CSV. We keep both the
/// dollar `f64` (for round-trip display) and the integer `micros`
/// (for arithmetic). Once micros is computed we never touch the f64
/// again in any comparison.
#[derive(Debug, Clone, Deserialize)]
struct RawTxn {
    timestamp: u64,
    sender: String,
    recipient: String,
    amount_usd: f64,
}

#[derive(Debug, Clone)]
struct Txn {
    timestamp: u64,
    sender: String,
    recipient: String,
    /// Microdollars: $1.00 == 1_000_000.
    micros: u64,
}

/// One row of the per-window summary table.
#[derive(Debug, Clone)]
struct WindowResult {
    label: String,
    txn_count: usize,
    gross_micros: u64,
    bilateral_micros: u64,
    multilateral_micros: u64,
    cycles_found: usize,
    /// The peak gross volume across any single chunk in this window —
    /// the most you'd be exposed to mid-window if a counterparty
    /// defaulted before settlement.
    max_exposure_micros: u64,
}

// =====================================================================
// Money conversion
// =====================================================================

/// Convert a USD `f64` to integer microdollars. Rounds to the nearest
/// micro-cent. Returns 0 for sub-rounding amounts; callers should treat
/// 0 as "drop this row" (CSV dust).
fn usd_to_micros(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    (usd * 1_000_000.0).round() as u64
}

/// Display helper. We truncate to 2 dp because that's what dollar
/// summaries are read at — the underlying integer is always exact.
fn micros_to_dollars(micros: u64) -> f64 {
    micros as f64 / 1_000_000.0
}

/// Helper specified in the brief. Long opaque IDs (wallet addresses,
/// agent IDs) are abbreviated for readability. Kept here for callers
/// that want to format a per-party report later.
#[allow(dead_code)]
fn truncate_addr(addr: &str) -> String {
    if addr.chars().count() > 12 {
        let chars: Vec<char> = addr.chars().collect();
        let head: String = chars[..6].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}...{tail}")
    } else {
        addr.to_string()
    }
}

// =====================================================================
// CSV ingest
// =====================================================================

/// Read the CSV, drop dust + malformed rows, sort by timestamp.
///
/// We tolerate parse errors row-by-row (warn, skip) because a
/// researcher running this on a 5M-row export should not crash on
/// a single bad line — they should see the warning and keep going.
fn load_txns(path: &PathBuf) -> Result<Vec<Txn>, String> {
    let mut rdr = csv::Reader::from_path(path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;

    let mut txns = Vec::new();
    let mut dropped = 0usize;
    let mut malformed = 0usize;

    for (line, row) in rdr.deserialize::<RawTxn>().enumerate() {
        match row {
            Ok(raw) => {
                let micros = usd_to_micros(raw.amount_usd);
                if micros == 0 {
                    dropped += 1;
                    continue;
                }
                if raw.sender == raw.recipient {
                    // Self-transfer is meaningless for netting; drop it
                    // rather than silently inflate gross_volume.
                    dropped += 1;
                    continue;
                }
                txns.push(Txn {
                    timestamp: raw.timestamp,
                    sender: raw.sender,
                    recipient: raw.recipient,
                    micros,
                });
            }
            Err(e) => {
                malformed += 1;
                // +2 to convert csv's 0-indexed data row to a human
                // line number (header counts as 1).
                eprintln!("  warn: skipping malformed row {} ({e})", line + 2);
            }
        }
    }

    if dropped > 0 {
        eprintln!("  note: dropped {dropped} rows (dust or self-transfer)");
    }
    if malformed > 0 {
        eprintln!("  note: skipped {malformed} malformed rows");
    }

    // Sort ascending by timestamp; ties are stable (Rust's sort is
    // stable by default, so equal timestamps keep CSV order).
    txns.sort_by_key(|t| t.timestamp);
    Ok(txns)
}

// =====================================================================
// Bilateral netting
// =====================================================================

/// Build the bilateral-netted obligation graph from a slice of txns.
///
/// For every unordered pair {A, B} we offset A→B against B→A. The
/// surviving direction is added to the graph as a single positive
/// edge. Pairs that cancel exactly leave no edge.
///
/// Return shape: `graph[from][to] = micros`. We enforce one direction
/// per pair: a pair {A, B} appears as either A→B or B→A, never both.
fn bilateral_net(
    txns: &[Txn],
) -> (HashMap<String, HashMap<String, i64>>, u64 /* gross */) {
    // First pass: accumulate gross flow per directed pair.
    // Using i64 here because we'll subtract counter-flows next.
    let mut flow: HashMap<(String, String), i64> = HashMap::new();
    let mut gross: u64 = 0;

    for t in txns {
        gross = gross.saturating_add(t.micros);
        let key = (t.sender.clone(), t.recipient.clone());
        let entry = flow.entry(key).or_insert(0);
        // Cast is safe: a single CSV row's micros fits in i64 (USD
        // amounts in any plausible dataset are well under 2^63 micros).
        *entry += t.micros as i64;
    }

    // Second pass: walk each pair and offset against its reverse.
    // Use a `done` set so we don't process {A, B} twice when we hit
    // both directed orderings.
    let mut graph: HashMap<String, HashMap<String, i64>> = HashMap::new();
    let mut done: HashSet<(String, String)> = HashSet::new();

    for ((a, b), &fwd) in flow.iter() {
        if done.contains(&(a.clone(), b.clone())) {
            continue;
        }
        let rev = flow.get(&(b.clone(), a.clone())).copied().unwrap_or(0);
        let net = fwd - rev;

        if net > 0 {
            graph
                .entry(a.clone())
                .or_default()
                .insert(b.clone(), net);
        } else if net < 0 {
            graph
                .entry(b.clone())
                .or_default()
                .insert(a.clone(), -net);
        }
        // net == 0: perfect offset, no edge

        done.insert((a.clone(), b.clone()));
        done.insert((b.clone(), a.clone()));
    }

    (graph, gross)
}

/// Sum every positive edge weight in a graph. Used to compute
/// bilateral_net and (after cycle cancellation) multilateral_net.
fn graph_total(graph: &HashMap<String, HashMap<String, i64>>) -> u64 {
    let mut total: i64 = 0;
    for outbound in graph.values() {
        for &w in outbound.values() {
            if w > 0 {
                total += w;
            }
        }
    }
    total as u64
}

// =====================================================================
// Cycle detection (DFS) — verbatim from src/netting.rs
// =====================================================================

/// DFS cycle finder over the obligation graph.
///
/// Returns `Some(cycle)` where `cycle` is a list of node IDs starting
/// and ending with the same node (`[A, B, C, A]` describes A→B→C→A).
/// Returns `None` once the graph is acyclic.
///
/// Edges with weight ≤ 0 are treated as absent (cycle cancellation
/// drives them to 0 and we leave them in the map for simplicity).
///
/// This is the production cycle-finder (`src/netting.rs::find_cycle`)
/// with one deviation: the outer key iteration and per-node neighbor
/// expansion are sorted alphabetically. Greedy cycle cancellation is
/// sensitive to traversal order — different cycle choices leave
/// different residual flows even though every order is correct. Rust's
/// `HashMap::new()` uses a per-instance random seed (RandomState
/// increments an atomic counter), so two maps with identical content
/// in the same process can iterate differently. Sorting makes the
/// algorithm reproducible across runs and across the windowed vs.
/// full-batch invocations within a single run.
fn find_cycle(graph: &HashMap<String, HashMap<String, i64>>) -> Option<Vec<String>> {
    let mut globally_done: HashSet<&str> = HashSet::new();

    let mut start_keys: Vec<&String> = graph.keys().collect();
    start_keys.sort();

    // Helper: collect a node's outbound edges in deterministic order.
    // We sort by neighbor name; the DFS pops from the back of the Vec,
    // so the alphabetically-FIRST neighbor is explored last. That's
    // consistent across calls — any total order works as long as it's
    // stable.
    fn sorted_neighbors<'a>(
        graph: &'a HashMap<String, HashMap<String, i64>>,
        node: &str,
    ) -> Vec<(&'a str, &'a i64)> {
        let mut v: Vec<(&str, &i64)> = graph
            .get(node)
            .map(|m| m.iter().map(|(k, v)| (k.as_str(), v)).collect())
            .unwrap_or_default();
        v.sort_by_key(|(k, _)| *k);
        v
    }

    for start in start_keys {
        if globally_done.contains(start.as_str()) {
            continue;
        }

        let mut on_path: HashSet<&str> = HashSet::new();
        let mut stack: Vec<(&str, Vec<(&str, &i64)>)> = Vec::new();

        on_path.insert(start.as_str());
        stack.push((start.as_str(), sorted_neighbors(graph, start)));

        while let Some((_, ref mut edges)) = stack.last_mut() {
            if let Some((next, weight)) = edges.pop() {
                if *weight <= 0 {
                    continue;
                }
                if on_path.contains(next) {
                    let mut cycle: Vec<String> = stack
                        .iter()
                        .map(|(node, _)| *node)
                        .skip_while(|node| *node != next)
                        .map(|node| node.to_owned())
                        .collect();
                    cycle.push(next.to_owned());
                    return Some(cycle);
                }
                if !globally_done.contains(next) {
                    on_path.insert(next);
                    let neighbors = sorted_neighbors(graph, next);
                    stack.push((next, neighbors));
                }
            } else {
                let (finished, _) = stack.pop().unwrap();
                on_path.remove(finished);
                globally_done.insert(finished);
            }
        }
    }
    None
}

// =====================================================================
// Multilateral netting (cycle cancellation)
// =====================================================================

/// Greedy cycle cancellation. While a cycle exists, find its minimum
/// edge weight and subtract it from every edge in the cycle. Edges
/// driven to zero are pruned.
///
/// Returns the number of cycles cancelled. The graph is mutated
/// in place; sum its remaining edges to get `multilateral_net`.
fn cancel_cycles(graph: &mut HashMap<String, HashMap<String, i64>>) -> usize {
    let mut cycles = 0usize;
    // Hard cap to bound runtime in pathological cases. With well-
    // formed financial graphs this is never approached.
    let max_iterations = 10_000;

    while let Some(cycle) = find_cycle(graph) {
        if cycles >= max_iterations {
            eprintln!("  warn: cycle-cancellation hit {max_iterations}-iter cap; stopping");
            break;
        }

        // Find the minimum edge weight along the cycle.
        let mut min_weight = i64::MAX;
        for window in cycle.windows(2) {
            let (a, b) = (&window[0], &window[1]);
            let w = graph
                .get(a)
                .and_then(|m| m.get(b))
                .copied()
                .unwrap_or(0);
            if w > 0 && w < min_weight {
                min_weight = w;
            }
        }
        if min_weight == i64::MAX || min_weight <= 0 {
            // Should not happen — find_cycle only returns positive-
            // weight cycles. Bail to avoid an infinite loop.
            break;
        }

        // Subtract the min from every edge in the cycle. Prune any
        // edge that hits zero so future find_cycle calls don't waste
        // work walking dead edges.
        for window in cycle.windows(2) {
            let (a, b) = (window[0].clone(), window[1].clone());
            if let Some(outbound) = graph.get_mut(&a) {
                if let Some(w) = outbound.get_mut(&b) {
                    *w -= min_weight;
                    if *w <= 0 {
                        outbound.remove(&b);
                    }
                }
                if outbound.is_empty() {
                    graph.remove(&a);
                }
            }
        }

        cycles += 1;
    }

    cycles
}

// =====================================================================
// Windowed run
// =====================================================================

/// Run bilateral + multilateral netting across the txn list, batched
/// into chunks of `window_size`. `window_size = 0` means a single
/// batch over the entire dataset.
fn run_window(txns: &[Txn], window_size: usize, label: &str) -> WindowResult {
    let chunk_size = if window_size == 0 || window_size >= txns.len() {
        txns.len().max(1)
    } else {
        window_size
    };

    let mut gross: u64 = 0;
    let mut bilateral: u64 = 0;
    let mut multilateral: u64 = 0;
    let mut cycles_found = 0usize;
    let mut max_exposure: u64 = 0;

    for chunk in txns.chunks(chunk_size) {
        let (mut graph, chunk_gross) = bilateral_net(chunk);
        gross += chunk_gross;
        max_exposure = max_exposure.max(chunk_gross);

        let chunk_bilateral = graph_total(&graph);
        bilateral += chunk_bilateral;

        cycles_found += cancel_cycles(&mut graph);
        multilateral += graph_total(&graph);
    }

    WindowResult {
        label: label.to_string(),
        txn_count: txns.len(),
        gross_micros: gross,
        bilateral_micros: bilateral,
        multilateral_micros: multilateral,
        cycles_found,
        max_exposure_micros: max_exposure,
    }
}

// =====================================================================
// Conservation invariant
// =====================================================================

/// Sum of (received - sent) per party across a list of directed
/// transfers expressed as (from, to, micros). i128 to avoid overflow
/// when summing very large datasets.
fn net_positions(transfers: &[(String, String, i64)]) -> HashMap<String, i128> {
    let mut net: HashMap<String, i128> = HashMap::new();
    for (from, to, m) in transfers {
        *net.entry(from.clone()).or_insert(0) -= *m as i128;
        *net.entry(to.clone()).or_insert(0) += *m as i128;
    }
    net
}

/// Verify that the net position of every party is preserved by
/// netting. This is the existential correctness check: a netting
/// algorithm that changes any party's net position has stolen from
/// them.
fn check_conservation(
    txns: &[Txn],
    netted_graph: &HashMap<String, HashMap<String, i64>>,
) -> Result<(), Vec<(String, i128, i128)>> {
    let raw: Vec<(String, String, i64)> = txns
        .iter()
        .map(|t| (t.sender.clone(), t.recipient.clone(), t.micros as i64))
        .collect();
    let raw_net = net_positions(&raw);

    let netted: Vec<(String, String, i64)> = netted_graph
        .iter()
        .flat_map(|(from, outbound)| {
            outbound
                .iter()
                .filter(|(_, &w)| w > 0)
                .map(move |(to, &w)| (from.clone(), to.clone(), w))
        })
        .collect();
    let netted_net = net_positions(&netted);

    // Union of party IDs from both views — a party who appears only
    // in one side should be reported (they're the most suspicious).
    let mut all_parties: HashSet<&String> = HashSet::new();
    all_parties.extend(raw_net.keys());
    all_parties.extend(netted_net.keys());

    let mut diffs: Vec<(String, i128, i128)> = Vec::new();
    for p in all_parties {
        let r = raw_net.get(p).copied().unwrap_or(0);
        let n = netted_net.get(p).copied().unwrap_or(0);
        if r != n {
            diffs.push((p.clone(), r, n));
        }
    }
    diffs.sort_by(|a, b| a.0.cmp(&b.0));
    if diffs.is_empty() {
        Ok(())
    } else {
        Err(diffs)
    }
}

// =====================================================================
// Output
// =====================================================================

fn print_header(input: &PathBuf, txns: &[Txn], windows: &[(String, usize)]) {
    let unique: HashSet<&str> = txns
        .iter()
        .flat_map(|t| [t.sender.as_str(), t.recipient.as_str()])
        .collect();
    let gross_micros: u64 = txns.iter().map(|t| t.micros).sum();
    let (first_ts, last_ts) = match (txns.first(), txns.last()) {
        (Some(f), Some(l)) => (f.timestamp, l.timestamp),
        _ => (0, 0),
    };
    let span_hours = (last_ts.saturating_sub(first_ts)) as f64 / 3600.0;

    let window_labels: Vec<String> = windows.iter().map(|(s, _)| s.clone()).collect();

    println!("================================================================");
    println!("NETSIM — Offline Netting Simulator");
    println!("================================================================");
    println!("  Input:          {}", input.display());
    println!("  Transactions:   {}", txns.len());
    println!("  Unique parties: {}", unique.len());
    println!("  Gross volume:   ${:.2}", micros_to_dollars(gross_micros));
    println!("  Time span:      {first_ts} → {last_ts} ({span_hours:.1} hours)");
    println!("  Windows:        [{}]", window_labels.join(", "));
    println!("================================================================");
}

fn print_summary_table(results: &[WindowResult]) {
    println!();
    println!(
        "  {:>6}  {:>7}  {:>12}  {:>12}  {:>12}  {:>7}  {:>10}",
        "window", "txns", "gross($)", "bi_net($)", "ml_net($)", "cycles", "ml_compress"
    );
    println!("  {}", "-".repeat(80));
    for r in results {
        let compress = if r.gross_micros == 0 {
            0.0
        } else {
            1.0 - (r.multilateral_micros as f64 / r.gross_micros as f64)
        };
        println!(
            "  {:>6}  {:>7}  {:>12.2}  {:>12.2}  {:>12.2}  {:>7}  {:>9.1}%",
            r.label,
            r.txn_count,
            micros_to_dollars(r.gross_micros),
            micros_to_dollars(r.bilateral_micros),
            micros_to_dollars(r.multilateral_micros),
            r.cycles_found,
            compress * 100.0,
        );
    }
}

fn print_tradeoff_table(results: &[WindowResult]) {
    println!();
    println!("--- Compression / Exposure tradeoff ---");
    println!(
        "  {:>6}  {:>11}  {:>12}  {:>15}",
        "window", "compression", "max_exposure", "exposure/gross"
    );
    println!("  {}", "-".repeat(52));
    for r in results {
        let compress = if r.gross_micros == 0 {
            0.0
        } else {
            1.0 - (r.multilateral_micros as f64 / r.gross_micros as f64)
        };
        let exposure_ratio = if r.gross_micros == 0 {
            0.0
        } else {
            r.max_exposure_micros as f64 / r.gross_micros as f64
        };
        println!(
            "  {:>6}  {:>10.1}%  {:>12.2}  {:>14.1}%",
            r.label,
            compress * 100.0,
            micros_to_dollars(r.max_exposure_micros),
            exposure_ratio * 100.0,
        );
    }
}

// =====================================================================
// CLI parsing helpers
// =====================================================================

/// Parse `--windows` into a list of `(display_label, numeric_size)`.
/// `0` and `all` both map to a full-batch run displayed as `all`.
fn parse_windows(spec: &str) -> Result<Vec<(String, usize)>, String> {
    let mut out = Vec::new();
    for raw in spec.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        if token.eq_ignore_ascii_case("all") || token == "0" {
            out.push(("all".to_string(), 0));
            continue;
        }
        let n: usize = token
            .parse()
            .map_err(|e| format!("invalid window size '{token}': {e}"))?;
        out.push((token.to_string(), n));
    }
    if out.is_empty() {
        return Err("no window sizes provided".to_string());
    }
    Ok(out)
}

// =====================================================================
// main
// =====================================================================

fn run(cli: Cli) -> Result<(), String> {
    let windows = parse_windows(&cli.windows)?;
    let txns = load_txns(&cli.input)?;

    if txns.is_empty() {
        eprintln!("  error: no usable transactions in {}", cli.input.display());
        return Err("empty input".to_string());
    }

    print_header(&cli.input, &txns, &windows);

    eprintln!();
    let mut results: Vec<WindowResult> = Vec::with_capacity(windows.len());
    for (label, size) in &windows {
        let r = run_window(&txns, *size, label);
        let bi = if r.gross_micros == 0 {
            0.0
        } else {
            1.0 - (r.bilateral_micros as f64 / r.gross_micros as f64)
        };
        let ml = if r.gross_micros == 0 {
            0.0
        } else {
            1.0 - (r.multilateral_micros as f64 / r.gross_micros as f64)
        };
        eprintln!(
            "  window={:<8} ... bilateral={:.1}%  multilateral={:.1}%  cycles={}",
            label,
            bi * 100.0,
            ml * 100.0,
            r.cycles_found,
        );
        results.push(r);
    }

    print_summary_table(&results);
    print_tradeoff_table(&results);

    // Conservation + monotonicity check, run on a fresh full-batch
    // pass. We re-net here rather than reusing the windowed result so
    // the check is unambiguous about what graph it's verifying.
    let (mut graph, gross) = bilateral_net(&txns);
    let _ = cancel_cycles(&mut graph);
    let multilateral = graph_total(&graph);

    println!();
    println!("--- Invariant checks (full-batch) ---");
    match check_conservation(&txns, &graph) {
        Ok(()) => println!("  Conservation: OK"),
        Err(diffs) => {
            for (party, before, after) in &diffs {
                println!(
                    "  CONSERVATION FAIL: {party} before={} after={}",
                    *before as f64 / 1_000_000.0,
                    *after as f64 / 1_000_000.0,
                );
            }
            return Err(format!("conservation failed for {} parties", diffs.len()));
        }
    }

    let mono_ok = multilateral <= gross;
    println!(
        "  Monotonicity (ml_net <= gross): {} ({:.2} <= {:.2})",
        if mono_ok { "OK" } else { "FAIL" },
        micros_to_dollars(multilateral),
        micros_to_dollars(gross),
    );
    if !mono_ok {
        return Err("monotonicity failed".to_string());
    }

    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("netsim: {e}");
            ExitCode::FAILURE
        }
    }
}

// =====================================================================
// Tests
// =====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn t(ts: u64, s: &str, r: &str, micros: u64) -> Txn {
        Txn {
            timestamp: ts,
            sender: s.to_string(),
            recipient: r.to_string(),
            micros,
        }
    }

    #[test]
    fn usd_to_micros_rounds_correctly() {
        assert_eq!(usd_to_micros(0.50), 500_000);
        assert_eq!(usd_to_micros(1.234567), 1_234_567);
        assert_eq!(usd_to_micros(0.0000004), 0);
        assert_eq!(usd_to_micros(-1.0), 0);
        assert_eq!(usd_to_micros(f64::NAN), 0);
    }

    #[test]
    fn bilateral_offsets_two_directions() {
        // A pays B 0.50, B pays A 0.30. Net: A→B 0.20.
        let txns = vec![
            t(1, "a", "b", 500_000),
            t(2, "b", "a", 300_000),
        ];
        let (g, gross) = bilateral_net(&txns);
        assert_eq!(gross, 800_000);
        assert_eq!(g.get("a").and_then(|m| m.get("b")).copied(), Some(200_000));
        assert!(g.get("b").map(|m| m.get("a").is_none()).unwrap_or(true));
    }

    #[test]
    fn three_party_cycle_collapses_to_zero() {
        // A→B 1, B→C 1, C→A 1 — perfect cycle, all should net to zero.
        let txns = vec![
            t(1, "a", "b", 1_000_000),
            t(2, "b", "c", 1_000_000),
            t(3, "c", "a", 1_000_000),
        ];
        let (mut g, gross) = bilateral_net(&txns);
        assert_eq!(gross, 3_000_000);
        let cycles = cancel_cycles(&mut g);
        assert_eq!(cycles, 1);
        assert_eq!(graph_total(&g), 0);
    }

    #[test]
    fn conservation_holds_for_random_mix() {
        let txns = vec![
            t(1, "a", "b", 500_000),
            t(2, "b", "c", 300_000),
            t(3, "c", "a", 200_000),
            t(4, "a", "b", 400_000),
            t(5, "c", "d", 150_000),
            t(6, "d", "a", 90_000),
        ];
        let (mut g, _) = bilateral_net(&txns);
        cancel_cycles(&mut g);
        assert!(check_conservation(&txns, &g).is_ok());
    }

    #[test]
    fn windowed_aggregates_match_chunks() {
        let txns = vec![
            t(1, "a", "b", 100_000),
            t(2, "b", "a", 100_000),
            t(3, "a", "b", 100_000),
            t(4, "b", "a", 100_000),
        ];
        // window=2 batches into pairs that each net to zero.
        let r = run_window(&txns, 2, "2");
        assert_eq!(r.gross_micros, 400_000);
        assert_eq!(r.bilateral_micros, 0);
        assert_eq!(r.multilateral_micros, 0);
    }
}
