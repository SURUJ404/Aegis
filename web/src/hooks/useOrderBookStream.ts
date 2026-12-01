import { useEffect, useRef, useState } from 'react';

export interface BookLevel {
  price: number;
  size: number;
}

export interface EngineTelemetry {
  p50_ns: number;
  p99_ns: number;
  p999_ns: number;
  sample_count: number;
}

export interface TerminalFeedState {
  mode: 'LIVE_RUST_ENGINE' | 'WAKING_BACKEND_SIM';
  bids: BookLevel[];
  asks: BookLevel[];
  latency: EngineTelemetry;
}

/** Local book used while a free-tier backend is waking from sleep. */
export type BookFallback = () => { bids: BookLevel[]; asks: BookLevel[] } | null;

const EMPTY_LATENCY: EngineTelemetry = { p50_ns: 0, p99_ns: 0, p999_ns: 0, sample_count: 0 };

/**
 * Live order-book + engine-latency stream.
 *
 * WebSocket frames arrive at feed speed but are written into a mutable ref and
 * flushed to React state at most once per animation frame (60fps), so a fast
 * feed cannot thrash the DOM. On a cold free-tier host it polls `/health`
 * first, keeps the local `fallback` ladder on screen while the container wakes,
 * then seamlessly upgrades to the live Rust WebSocket once it connects.
 */
export function useOrderBookStream(wsUrl: string, healthUrl: string, fallback?: BookFallback) {
  const [state, setState] = useState<TerminalFeedState>({
    mode: 'WAKING_BACKEND_SIM',
    bids: [],
    asks: [],
    latency: EMPTY_LATENCY,
  });

  // Mutable buffer updated at full WebSocket speed without triggering renders.
  const bufferRef = useRef<TerminalFeedState>(state);
  const dirtyRef = useRef(false);

  useEffect(() => {
    let ws: WebSocket | null = null;
    let rafId = 0;
    let retryTimer = 0;
    let active = true;

    const renderLoop = () => {
      if (dirtyRef.current) {
        dirtyRef.current = false;
        setState({ ...bufferRef.current });
      }
      rafId = requestAnimationFrame(renderLoop);
    };
    rafId = requestAnimationFrame(renderLoop);

    // Show the local simulator while the backend is unreachable/waking.
    const seedFallback = () => {
      if (!fallback) return;
      const fb = fallback();
      if (!fb) return;
      bufferRef.current.bids = fb.bids;
      bufferRef.current.asks = fb.asks;
      bufferRef.current.mode = 'WAKING_BACKEND_SIM';
      bufferRef.current.latency = EMPTY_LATENCY;
      dirtyRef.current = true;
    };
    seedFallback();

    const connect = async () => {
      try {
        const res = await fetch(healthUrl, { cache: 'no-store' });
        if (!res.ok || !active) throw new Error('Backend warming up');

        ws = new WebSocket(wsUrl);
        ws.onopen = () => {
          bufferRef.current.mode = 'LIVE_RUST_ENGINE';
          dirtyRef.current = true;
        };
        ws.onmessage = (event) => {
          const msg = JSON.parse(event.data);
          if (msg.bids) bufferRef.current.bids = msg.bids;
          if (msg.asks) bufferRef.current.asks = msg.asks;
          if (msg.latency) bufferRef.current.latency = msg.latency;
          dirtyRef.current = true;
        };
        ws.onclose = () => {
          if (!active) return;
          seedFallback();
          retryTimer = window.setTimeout(connect, 3000);
        };
      } catch {
        if (!active) return;
        seedFallback();
        retryTimer = window.setTimeout(connect, 2500);
      }
    };

    void connect();

    return () => {
      active = false;
      cancelAnimationFrame(rafId);
      clearTimeout(retryTimer);
      ws?.close();
    };
  }, [wsUrl, healthUrl, fallback]);

  return state;
}
