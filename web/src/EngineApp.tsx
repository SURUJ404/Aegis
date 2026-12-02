import { useCallback, useEffect, useReducer, useRef, useState } from "react";
import type { CSSProperties, PointerEvent as RPE } from "react";
import { apiUrl, executeSolanaSwap, fetchIndexerStatus, killSwitch, postControl, quoteSolanaSwap, setApiToken, startPolling, websocketUrl } from "./api";
import type { IndexerStatus, SolanaSwapQuote, SolanaSwapSide } from "./api";
import { useOrderBookStream } from "./hooks/useOrderBookStream";
import type { BookResponse, Snapshot } from "./types";
import { createSim, viewOf, type Entry, type Lvl, type Side } from "./sim";
import { liveView } from "./live";
import SolanaMempool from "./SolanaMempool";

const demo = new URLSearchParams(location.search).has("demo");
const demoSims = {
  BTC: createSim(),
  SOL: createSim({ seed: 47, initialPrice: 150, tick: 0.01 }),
};
type MarketKey = keyof typeof demoSims;
const isMarketSymbol = (symbol: string, base: string) =>
  symbol.toUpperCase().replace(/[^A-Z0-9]/g, "").startsWith(base);
const f = (n: number | null, d = 1) => (n === null ? "–" : n.toLocaleString("en-US", { minimumFractionDigits: d, maximumFractionDigits: d }));
const ns = (v: number) => (v <= 0 ? "–" : v < 1_000 ? `${v}ns` : v < 1_000_000 ? `${(v / 1_000).toFixed(1)}µs` : `${(v / 1_000_000).toFixed(2)}ms`);
const css = (n: string) => getComputedStyle(document.documentElement).getPropertyValue(n).trim();

export default function EngineApp() {
  const [, bump] = useReducer((x: number) => x + 1, 0);
  const [selectedMarket, setSelectedMarket] = useState<MarketKey>("BTC");
  const sim = demo ? demoSims[selectedMarket] : null;
  const [P, setPRaw] = useState(sim ? sim.log.length : 0);
  const playhead = sim ? Math.min(P, sim.log.length) : P;
  const [follow, setFollow] = useState(true);
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [tab, setTab] = useState<"log" | "fills" | "mine">("log");
  const [mobileTab, setMobileTab] = useState<"book" | "trade" | "positions" | "telemetry">("book");
  const [priceHistory, setPriceHistory] = useState<number[]>([]);
  const [side, setSide] = useState<Side>("b");
  const [px, setPx] = useState(""), [q, setQ] = useState("0.10"), [tif, setTif] = useState("GTC"), [msg, setMsg] = useState("");
  const [busy, setBusy] = useState(false);
  const [solanaSide, setSolanaSide] = useState<SolanaSwapSide>("buy");
  const [solanaAmount, setSolanaAmount] = useState("10");
  const [solanaQuote, setSolanaQuote] = useState<SolanaSwapQuote | null>(null);
  const [solanaSwapBusy, setSolanaSwapBusy] = useState(false);
  const [solanaSwapMessage, setSolanaSwapMessage] = useState("");
  const [unlock, setUnlock] = useState(false);
  const [tokenDraft, setTokenDraft] = useState("");
  const [solanaMempool, setSolanaMempool] = useState(false);
  const [indexer, setIndexer] = useState<IndexerStatus | null>(null);
  const handleUnauthorized = useCallback(() => setUnlock(true), []);
  const cv = useRef<HTMLCanvasElement>(null), pRef = useRef(P), followRef = useRef(true);
  pRef.current = playhead;
  followRef.current = follow;
  const len = sim ? sim.log.length : snap?.log?.head ?? 0;
  const st = snap?.state ?? null;
  const btcMarket = st?.market_state.find((m) => isMarketSymbol(m.symbol, "BTC"));
  const solMarket = st?.market_state.find((m) => isMarketSymbol(m.symbol, "SOL"));
  const market = selectedMarket === "SOL" ? solMarket : btcMarket;
  const selectedSymbol = market?.symbol;
  const stream = useOrderBookStream(websocketUrl("/api/v1/stream"), apiUrl("/healthz"));

  useEffect(() => {
    setPRaw(sim?.log.length ?? 0);
    setFollow(true);
    setPriceHistory([]);
  }, [selectedMarket, sim]);

  // Scrub to `p`; parking on the head resumes following the live log.
  const setP = (p: number) => {
    const hi = sim ? sim.log.length : len;
    const c = Math.max(0, Math.min(hi, p));
    setPRaw(c);
    if (!sim) setFollow(c >= hi);
  };

  useEffect(() => {
    if (sim) {
      const id = setInterval(() => { const live = pRef.current === sim.log.length; sim.gen(); if (live) setPRaw(sim.log.length); bump(); }, 900);
      return () => clearInterval(id);
    }
    return startPolling(
      (s) => {
        setSnap(s);
        setErr(null);
        if (followRef.current) setPRaw(s.log?.head ?? 0);
      },
      (error) => {
        setErr(error);
        if (error.includes("401")) setUnlock(true);
      },
      selectedSymbol,
    );
  }, [sim, selectedSymbol]);

  // Read-path health: the indexer is deliberately independent from the engine
  // API. A missing indexer simply disables the read-model chip.
  useEffect(() => {
    if (sim) {
      setIndexer(null);
      return;
    }
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const poll = async () => {
      try {
        const status = await fetchIndexerStatus();
        if (!stopped) setIndexer(status);
      } catch {
        if (!stopped) setIndexer(null);
      }
      if (!stopped) timer = setTimeout(poll, 1_500);
    };
    timer = setTimeout(poll, 0);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [sim, selectedSymbol]);

  // A control answer clears itself after a few seconds. One timer per message:
  // setting a new one re-arms it, so an earlier message's timer can never wipe
  // a later one early.
  useEffect(() => {
    if (!msg) return;
    const t = setTimeout(() => setMsg(""), 5_000);
    return () => clearTimeout(t);
  }, [msg]);

  const liveBook: BookResponse | null =
    !sim && snap && selectedSymbol === snap.state.market_state[0]?.symbol && stream.mode === "LIVE_RUST_ENGINE" && stream.bids.length
      ? {
          seq: snap.book?.seq ?? 0,
          bids: stream.bids.map((l) => ({ price: String(l.price), qty: String(l.size) })),
          asks: stream.asks.map((l) => ({ price: String(l.price), qty: String(l.size) })),
        }
      : snap && snap.bookSymbol === selectedSymbol ? snap.book : null;
  const v = sim
    ? viewOf(sim, playhead)
    : snap
        ? liveView(snap.state, liveBook, snap.log, follow ? null : P, selectedSymbol, selectedSymbol === snap.state.market_state[0]?.symbol)
        : null;
  const live = sim ? playhead === len : follow, canTrade = !!sim && live;
  const marketPositions = st?.positions.filter((position) => !market || position.symbol === market.symbol) ?? [];

  useEffect(() => {
    if (v?.mid == null || !Number.isFinite(v.mid)) return;
    const mid = v.mid;
    setPriceHistory((history) => {
      if (history[history.length - 1] === mid) return history;
      return [...history.slice(-47), mid];
    });
  }, [v?.mid]);

  useEffect(() => {
    const c = cv.current; if (!c || !v) return;
    const r = c.getBoundingClientRect(), d = devicePixelRatio || 1, x = c.getContext("2d")!;
    c.width = r.width * d; c.height = r.height * d; x.setTransform(d, 0, 0, d, 0, 0);
    const n = v.ticks.length, w = r.width / Math.max(1, n), off = v.tickFrom - 1;
    v.ticks.forEach((k, i) => {
      const h = k === "x" ? 0.3 : k === "k" ? 1 : k === "f" ? 0.9 : 0.55;
      x.fillStyle = css(k === "b" ? "--bid" : k === "a" ? "--ask" : k === "x" ? "--mute" : "--ink");
      x.fillRect(i * w, r.height * (1 - h), Math.max(1, w - 0.6), r.height * h);
    });
    x.fillStyle = css("--ink"); x.fillRect(Math.max(0, Math.min(r.width - 2, (playhead - off) * w - 1)), 0, 2, r.height);
  });

  const at = (e: RPE<HTMLCanvasElement>) => {
    const r = cv.current!.getBoundingClientRect(), n = v!.ticks.length;
    setP(v!.tickFrom - 1 + Math.round(((e.clientX - r.left) / r.width) * n));
  };
  const place = () => {
    const pr = parseFloat(px), qq = parseFloat(q);
    if (!sim) return;
    if (!(pr > 0) || !(qq > 0)) { setMsg("Enter a price and a size above zero."); return; }
    const e: Entry = { t: "place", side, px: pr, q: qq, tif, id: sim.uid(), own: true };
    sim.push(e); setP(sim.log.length);
    setMsg(e.rej ? `Rejected: ${e.rej.replace(/_/g, " ")}. The rejection is in the log.` : "Order accepted and logged.");
  };
  const requestSolanaQuote = async () => {
    setSolanaSwapBusy(true);
    setSolanaQuote(null);
    setSolanaSwapMessage("");
    try {
      const quote = await quoteSolanaSwap(solanaSide, solanaAmount);
      setSolanaQuote(quote);
      setSolanaSwapMessage("Quote ready. Review the minimum output before submitting.");
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (message.includes("401")) setUnlock(true);
      setSolanaSwapMessage(message);
    } finally {
      setSolanaSwapBusy(false);
    }
  };
  const submitSolanaSwap = async () => {
    if (!solanaQuote) return;
    const confirmed = window.confirm(
      `Submit a REAL Jupiter swap?\n\n${solanaQuote.input_amount} ${solanaQuote.input_token} → approximately ${solanaQuote.output_amount} ${solanaQuote.output_token}\nMinimum output: ${solanaQuote.minimum_output_amount} ${solanaQuote.output_token}\n\nThis is a mainnet transaction and cannot be cancelled after submission.`,
    );
    if (!confirmed) return;
    setSolanaSwapBusy(true);
    setSolanaSwapMessage("");
    try {
      const receipt = await executeSolanaSwap(
        solanaQuote.side,
        solanaQuote.input_amount,
        solanaQuote.minimum_output_base_units,
      );
      setSolanaQuote(null);
      setSolanaSwapMessage(
        `Confirmed: ${receipt.input_amount} ${solanaQuote.input_token} → ${receipt.output_amount} ${solanaQuote.output_token}. Signature ${receipt.signature}`,
      );
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      if (message.includes("401")) setUnlock(true);
      setSolanaSwapMessage(message);
    } finally {
      setSolanaSwapBusy(false);
    }
  };
  const control = (action: "start" | "stop" | "reset") => {
    setBusy(true);
    postControl(action)
      .then((r) => setMsg(r.accepted ? `${action}: ${r.message}` : `${action} failed: ${r.message}`))
      .catch((e) => {
        const message = e instanceof Error ? e.message : String(e);
        if (message.includes("401")) setUnlock(true);
        setMsg(`${action} failed: ${message}`);
      })
      .finally(() => setBusy(false));
  };
  const kill = (halted: boolean) => {
    if (sim) { sim.push({ t: "kill", on: !sim.hs.halted, own: true }); setP(sim.log.length); return; }
    // The engine clears the halt on `reset`; there is no separate release.
    if (halted) { control("reset"); return; }
    if (!window.confirm("Emergency stop: halt strategy execution immediately?")) return;
    const reason = window.prompt("Kill switch reason:");
    if (reason === null) return;
    setBusy(true);
    killSwitch(reason)
      .then((r) => setMsg(`kill: ${r.message}`))
      .catch((e) => {
        const message = e instanceof Error ? e.message : String(e);
        if (message.includes("401")) setUnlock(true);
        setMsg(`kill failed: ${message}`);
      })
      .finally(() => setBusy(false));
  };
  const rows = (ls: Lvl[], s: Side, max: number) => {
    let c = 0;
    return ls.map((l) => { c += l.q; return (
      <div key={l.px} className={`row ${s} num${l.own ? " own" : ""}`} style={{ "--w": `${(c / max) * 100}%` } as CSSProperties}
        onClick={() => { setPx(String(l.px)); setSide(s === "a" ? "b" : "a"); }}>
        <span>{f(l.px, priceDigits)}</span><span>{f(l.q, 2)}</span><span>{f(c, 2)}</span>
      </div>); });
  };

  if (unlock) return (
    <div className="app">
      <div className="auth-backdrop">
        <form className="panel auth-modal" onSubmit={(event) => {
          event.preventDefault();
          setApiToken(tokenDraft.trim());
          setTokenDraft("");
          setUnlock(false);
          setErr(null);
        }}>
          <h2>Unlock Orbit Flare</h2>
          <p>Enter the API token to access engine state and controls.</p>
          <label>API token<input autoComplete="current-password" type="password" value={tokenDraft} onChange={(event) => setTokenDraft(event.target.value)} required /></label>
          <button className="btn primary" type="submit">Unlock</button>
        </form>
      </div>
    </div>
  );

  if (solanaMempool) return (
    <SolanaMempool
      onBack={() => setSolanaMempool(false)}
      onUnauthorized={handleUnauthorized}
      demo={demo}
    />
  );

  if (!v) return (
    <div className="app engine-app"><div className="banner">
      {err ? <>The API at /api/v1/state is unreachable ({err}). <a href="?demo">Open the demo data</a> to see the terminal without a backend.</> : "Connecting to the engine."}
      <button className="btn solana-open" onClick={() => setSolanaMempool(true)}>Open Solana Mempool</button>
    </div></div>
  );
  const max = Math.max(v.asks.reduce((a, l) => a + l.q, 0), v.bids.reduce((a, l) => a + l.q, 0), 1);
  const priceDigits = selectedMarket === "SOL" ? 2 : 1;
  const mine = v.mine.filter((o) => o.id);
  const realizedPnl = st?.inventory
    .filter((item) => !market || item.symbol === market.symbol)
    .reduce((total, item) => total + Number(item.realized_pnl), 0) ?? null;
  const displaySymbol = sim ? (selectedMarket === "SOL" ? "SOL-USDT" : "BTC-USDT-PERP") : market?.symbol ?? "–";
  const historyMin = Math.min(...priceHistory);
  const historyMax = Math.max(...priceHistory);
  const historyRange = historyMax - historyMin || 1;
  const pricePoints = priceHistory
    .map((price, index) => {
      const x = priceHistory.length < 2 ? 50 : (index / (priceHistory.length - 1)) * 100;
      const y = 44 - ((price - historyMin) / historyRange) * 38;
      return `${x},${y}`;
    })
    .join(" ");
  const mobileSections = [
    ["book", "Book"],
    ["trade", "Trade & Risk"],
    ["positions", "Positions & Fills"],
    ["telemetry", "Telemetry & Logs"],
  ] as const;
  const renderActivity = () => {
    if (tab === "mine") {
      if (!sim && selectedMarket === "SOL") return <div className="empty">The engine does not associate order-log entries with a market.</div>;
      if (!mine.length) return <div className="empty">No open orders.</div>;
      return mine.map((order) => (
        <div className="li" key={order.id}>
          <span className={order.side === "b" ? "bid-text" : "ask-text"}>{order.side === "b" ? "BUY" : "SELL"}</span>
          <span>{f(order.q, 2)} @ {f(order.px)}</span>
          {canTrade && <button className="btn sm" onClick={() => { sim!.push({ t: "cancel", id: order.id }); setP(sim!.log.length); }}>Cancel</button>}
        </div>
      ));
    }

    const activity = tab === "log" ? v.log : v.fills;
    if (!activity.length) return <div className="empty">Nothing here yet.</div>;
    return activity.map((row, index) => (
      <div className="li" key={index}>
        <span className="s">{row.n === null ? "" : `#${row.n}`}</span>
        {tab === "fills" && row.side && <span className={row.side === "b" ? "bid-text" : "ask-text"}>{row.side === "b" ? "BUY" : "SELL"}</span>}
        <span>{row.text}</span>{row.rej && <span className="rj">rejected: {row.rej}</span>}{row.own && <span className="s">yours</span>}
      </div>
    ));
  };
  return (
    <div className="app engine-app">
      <header className="engine-header">
        <div className="engine-brand">
          <div className="brand-mark">O</div>
          <div><h1>Orbit Flare</h1><span>MARKET OPERATIONS</span></div>
        </div>
        <div className="engine-instrument">
          <div className="market-switch" role="group" aria-label="Select market">
            <button type="button" className={selectedMarket === "BTC" ? "selected" : ""} aria-pressed={selectedMarket === "BTC"} disabled={!demo && !btcMarket} onClick={() => setSelectedMarket("BTC")}>BTC</button>
            <button
              type="button"
              className={selectedMarket === "SOL" ? "selected" : ""}
              aria-pressed={selectedMarket === "SOL"}
              aria-label={demo ? "SOL demo market" : solMarket ? "SOL market" : "SOL market not configured"}
              title={demo ? "Switch to the simulated SOL market" : solMarket ? "Switch to the configured SOL market" : "Configure a SOL symbol in the engine to enable this market"}
              disabled={!demo && !solMarket}
              onClick={() => setSelectedMarket("SOL")}
            >
              SOL{!demo && !solMarket ? <small>OFFLINE</small> : demo ? <small>DEMO</small> : null}
            </button>
          </div>
          <span className="market-symbol num">{displaySymbol}</span>
          <span className={`mode-badge${sim ? " sim" : ""}`}>{sim ? "SIMULATOR" : "PAPER"}</span>
        </div>
        <div className="engine-status">
          {!sim && <span className={`status-chip${stream.mode === "LIVE_RUST_ENGINE" ? " online" : ""}`}><i />{stream.mode === "LIVE_RUST_ENGINE" ? "Connected" : "Reconnecting"}</span>}
          {!sim && st && <span className={`status-chip${st.strategy_running ? " online" : ""}`}>{st.strategy_running ? "Engine Running" : "Engine Stopped"}</span>}
          {v.halted && <span className="status-chip danger">Kill Switch Engaged</span>}
        </div>
        <div className="engine-price">
          <span>MARK</span><strong className="num">{f(v.mid, priceDigits)}</strong>
          <small className="num">{f(v.spread, priceDigits)} spread</small>
        </div>
        <button className="btn solana-open" onClick={() => setSolanaMempool(true)}>Solana Mempool</button>
      </header>

      <nav className="mobile-workspace-nav" aria-label="Terminal workspace">
        {mobileSections.map(([id, label]) => (
          <button key={id} className={mobileTab === id ? "selected" : ""} aria-pressed={mobileTab === id} onClick={() => setMobileTab(id)}>{label}</button>
        ))}
      </nav>

      <main className="terminal-grid">
        <section className={`panel workspace-panel book-panel${mobileTab === "book" ? " mobile-active" : ""}`} data-workspace="book" aria-label="Live order book">
          <div className="panel-heading"><div><span className="eyebrow">MARKET DEPTH</span><h2>Order book</h2></div><span className="feed-indicator"><i />{stream.mode === "LIVE_RUST_ENGINE" ? "LIVE FEED" : "WAITING"}</span></div>
          <div className="colh"><span>Price</span><span>Size</span><span>Total</span></div>
          <div className="book-levels">
            {[...rows(v.asks, "a", max)].reverse()}
            <div className="spread num"><span>Spread <b>{f(v.spread, priceDigits)}</b></span><span>Last <b>{f(v.last, priceDigits)}</b></span></div>
            {rows(v.bids, "b", max)}
          </div>
          <div className="book-footer"><span>Sequence</span><b className="num">{f(v.seq, 0)}</b><span>Top levels</span><b>{v.bids.length + v.asks.length}</b></div>
        </section>

        <section className={`panel workspace-panel overview-panel${mobileTab === "positions" ? " mobile-active" : ""}`} data-workspace="positions" aria-label="Price, inventory, and fills">
          <div className="overview-top">
            <div><span className="eyebrow">PRICE & INVENTORY</span><h2>Session overview</h2></div>
            <span className="sequence-chip num">SEQ {f(v.seq, 0)}</span>
          </div>
          <div className="metric-cards">
            <div className="metric-card"><span>Mid price</span><strong className="num">{f(v.mid)}</strong><small>{market?.regime?.replace(/_/g, " ") ?? "Awaiting market state"}</small></div>
            <div className="metric-card"><span>{sim ? "Net position" : "Engine position"}</span><strong className="num">{f(v.pos, 4)}</strong><small>{sim ? "Base quantity" : "Across configured markets"}</small></div>
            <div className="metric-card"><span>Realized P&amp;L</span><strong className={`num${realizedPnl != null && realizedPnl < 0 ? " negative" : ""}`}>{realizedPnl == null ? "—" : f(realizedPnl, 2)}</strong><small>{realizedPnl == null ? "Not available in demo" : "From engine inventory"}</small></div>
          </div>
          <div className="chart-card">
            <div className="chart-heading"><div><span className="eyebrow">OBSERVED MARK</span><b>Recent price</b></div><span className="num">{priceHistory.length} samples</span></div>
            {priceHistory.length > 1
              ? <svg className="price-chart" viewBox="0 0 100 48" preserveAspectRatio="none" role="img" aria-label="Recent observed mid-price chart"><polyline points={pricePoints} /></svg>
              : <div className="chart-empty">Price history will appear as market updates arrive.</div>}
          </div>
          <div className="positions-summary">
            <div className="subheading"><h3>Positions</h3><span>{marketPositions.length} markets</span></div>
            {marketPositions.length
              ? marketPositions.slice(0, 6).map((position, index) => (
                <div className="position-row" key={`${position.venue}-${position.symbol}-${index}`}>
                  <span>{position.symbol}</span><span className="muted">{position.venue.toUpperCase()}</span><b className="num">{position.net_qty}</b><b className="num">{f(Number(position.realized_pnl), 2)}</b>
                </div>
              ))
              : <div className="empty compact">No reported positions.</div>}
          </div>
          <div className="fills-preview">
            <div className="subheading"><h3>Recent fills</h3><button className="text-button" onClick={() => { setTab("fills"); setMobileTab("telemetry"); }}>View all</button></div>
            {v.fills.slice(0, 4).length
              ? v.fills.slice(0, 4).map((fill, index) => <div className="fill-row" key={`${fill.n}-${index}`}><span className={fill.side === "b" ? "bid-text" : "ask-text"}>{fill.side === "b" ? "BUY" : "SELL"}</span><span>{fill.text}</span><span className="muted">#{fill.n ?? "—"}</span></div>)
              : <div className="empty compact">No fills in this view.</div>}
          </div>
        </section>

        <aside className={`workspace-panel trade-panel${mobileTab === "trade" ? " mobile-active" : ""}`} data-workspace="trade">
          <form className="panel order-ticket" onSubmit={(e) => e.preventDefault()}>
            <div className="panel-heading"><div><span className="eyebrow">ORDER ENTRY</span><h2>Manual ticket</h2></div><span className="read-only-badge">{sim ? "SIMULATED" : "READ ONLY"}</span></div>
            <div className="seg" role="group" aria-label="Order side">
              <button type="button" className="b" aria-pressed={side === "b"} onClick={() => setSide("b")}>Buy / Bid</button>
              <button type="button" className="a" aria-pressed={side === "a"} onClick={() => setSide("a")}>Sell / Ask</button>
            </div>
            <label>Price<input className="num" inputMode="decimal" value={px} onChange={(e) => setPx(e.target.value)} /></label>
            <div className="two">
              <label>Size<input className="num" inputMode="decimal" value={q} onChange={(e) => setQ(e.target.value)} /></label>
              <label>Time in force<select value={tif} onChange={(e) => setTif(e.target.value)}>
                <option value="GTC">Good till cancel</option><option value="IOC">Immediate or cancel</option>
                <option value="FOK">Fill or kill</option><option value="PO">Post only</option></select></label>
            </div>
            <button className="btn primary ticket-submit" disabled={!canTrade} onClick={place}>{sim ? "Place simulated order" : "Order entry unavailable"}</button>
            <div className="ticket-note" role="status">{sim ? msg || "Simulator orders only; no exchange orders are sent." : "This ticket is read-only for CEX orders. SOL/USDC swaps use the separate Jupiter panel."}</div>
          </form>
          {!sim && st?.solana_swap_enabled && <form className="panel order-ticket solana-swap-ticket" onSubmit={(event) => {
            event.preventDefault();
            void requestSolanaQuote();
          }}>
            <div className="panel-heading"><div><span className="eyebrow">JUPITER · SOLANA MAINNET</span><h2>One-shot swap</h2></div><span className="read-only-badge live-swap-badge">REAL FUNDS</span></div>
            <div className="seg" role="group" aria-label="Swap direction">
              <button type="button" className="b" aria-pressed={solanaSide === "buy"} onClick={() => { setSolanaSide("buy"); setSolanaQuote(null); }}>Buy SOL</button>
              <button type="button" className="a" aria-pressed={solanaSide === "sell"} onClick={() => { setSolanaSide("sell"); setSolanaQuote(null); }}>Sell SOL</button>
            </div>
            <label>{solanaSide === "buy" ? "Spend (USDC)" : "Sell (SOL)"}
              <input className="num" inputMode="decimal" type="number" min="0" step={solanaSide === "buy" ? "0.000001" : "0.000000001"} value={solanaAmount}
                onChange={(event) => { setSolanaAmount(event.target.value); setSolanaQuote(null); }} />
            </label>
            <button className="btn ticket-submit" type="submit" disabled={solanaSwapBusy || !solanaAmount}>
              {solanaSwapBusy ? "Working…" : "Get Jupiter quote"}
            </button>
            {solanaQuote && <div className="swap-quote" aria-live="polite">
              <div><span>Estimated output</span><b className="num">{solanaQuote.output_amount} {solanaQuote.output_token}</b></div>
              <div><span>Minimum output</span><b className="num">{solanaQuote.minimum_output_amount} {solanaQuote.output_token}</b></div>
              <small>Maximum slippage {(solanaQuote.slippage_bps / 100).toFixed(2)}%. Quotes are refreshed at submission.</small>
            </div>}
            <button className="btn primary ticket-submit" type="button" disabled={!solanaQuote || solanaSwapBusy || !st.strategy_running || v.halted} onClick={() => void submitSolanaSwap()}>
              {solanaSide === "buy" ? "Confirm buy SOL" : "Confirm sell SOL"}
            </button>
            <div className="ticket-note" role="status">{solanaSwapMessage || (!st.strategy_running ? "Start the engine to enable live swaps." : v.halted ? "Kill switch is engaged; live swaps are disabled." : "Each confirmed submission sends one bounded mainnet transaction.")}</div>
          </form>}
          <section className="panel risk-panel" aria-label="Risk limits and engine controls">
            <div className="panel-heading"><div><span className="eyebrow">RISK &amp; SAFETY</span><h2>Engine controls</h2></div><span className={v.halted ? "risk-state danger" : "risk-state"}>{v.halted ? "HALTED" : "ARMED"}</span></div>
            <div className="risk-stat"><span>Net position</span><b className="num">{f(v.pos, 4)}</b></div>
            <div className="risk-stat"><span>Open orders</span><b className="num">{mine.length}</b></div>
            <div className="risk-config-note">Risk limits are enforced by the engine; this API does not expose live editing.</div>
            {!sim && <div className="ctrl-row">
              <button className="btn" disabled={!st || st.strategy_running || v.halted || busy} onClick={() => control("start")}>Start Engine</button>
              <button className="btn" disabled={!st || !st.strategy_running || busy} onClick={() => control("stop")}>Stop Engine</button>
              <button className="btn" disabled={busy} onClick={() => control("reset")}>Reset Kill Switch</button>
            </div>}
            <button className={`btn emergency${v.halted ? " clear" : ""}`} disabled={sim ? !live : busy} onClick={() => kill(v.halted)}>{v.halted ? "Release Kill Switch" : "EMERGENCY KILL SWITCH"}</button>
            {!sim && msg && <div className="ticket-note" role="status">{msg}</div>}
          </section>
        </aside>

        <section className={`panel workspace-panel telemetry-panel${mobileTab === "telemetry" ? " mobile-active" : ""}`} data-workspace="telemetry" aria-label="Orders, fills, and telemetry">
          <div className="telemetry-heading">
            <div><span className="eyebrow">ACTIVITY</span><h2>Orders &amp; event log</h2></div>
            <div className="telemetry-stats">
              <span className="num">p50 {ns(stream.latency.p50_ns)}</span><span className="num">p99 {ns(stream.latency.p99_ns)}</span>
              <span className="hash-badge num" title={v.hash ?? undefined}>{v.hash ? `HASH ${v.hash.slice(0, 10)}…` : "HASH —"}</span>
              <span
                className={`hash-badge num${indexer?.errors || indexer?.gaps ? " danger" : ""}`}
                title={indexer
                  ? `Indexer read model: seq ${indexer.last_global_seq}, offset ${indexer.next_offset}/${indexer.high_watermark}, ${indexer.counts.fills} fills, ${indexer.errors} errors, ${indexer.gaps} gaps`
                  : "Indexer read model is offline"}
              >
                {indexer
                  ? `IDX ${indexer.last_global_seq} · ${indexer.lag_records} lag`
                  : "IDX offline"}
              </span>
            </div>
          </div>
          {!sim && selectedMarket === "SOL" && <div className="market-scope-note">SOL price and order book are market-specific. The engine order log, fills, and risk remain shared across configured symbols.</div>}
          <div className="tape-controls">
            <div className="tabs" role="tablist">
              {(["log", "fills", "mine"] as const).map((t) => (
                <button key={t} role="tab" aria-selected={tab === t} onClick={() => setTab(t)}>{t === "log" ? "Event log" : t === "fills" ? "Fills" : "My orders"}</button>))}
            </div>
            <div className="sequence-control">
              <span>Sequence <b className="num">{f(v.seq, 0)}</b> / <span className="num">{f(v.len, 0)}</span></span>
              {!live && <button className="text-button" onClick={() => setP(len)}>Return to live</button>}
            </div>
          </div>
          {(sim || v.ticks.length > 0) && <canvas className={`event-tape${live ? "" : " replay"}`} ref={cv} tabIndex={0} role="slider" aria-label="Replay position in the order log" aria-valuemin={0} aria-valuemax={len} aria-valuenow={playhead}
            onPointerDown={(e) => { e.currentTarget.setPointerCapture(e.pointerId); at(e); }}
            onPointerMove={(e) => { if (e.currentTarget.hasPointerCapture(e.pointerId)) at(e); }}
            onKeyDown={(e) => { const k = ({ ArrowLeft: -1, ArrowRight: 1, Home: -1e9, End: 1e9 } as Record<string, number>)[e.key]; if (k) { e.preventDefault(); setP(playhead + k * (e.shiftKey ? 10 : 1)); } }} />}
          <div className="list num">
            {renderActivity()}
          </div>
          <div className="log-footnote">{!snap?.log && !sim ? "No order log: the engine opened no WAL." : live ? "Following the live event stream." : "Replay view: order submission is disabled."}</div>
        </section>
      </main>
      <div className="mobile-emergency">
        <button className={`btn emergency${v.halted ? " clear" : ""}`} disabled={sim ? !live : busy} onClick={() => kill(v.halted)}>{v.halted ? "Release Kill Switch" : "EMERGENCY KILL SWITCH"}</button>
      </div>
    </div>
  );
}
