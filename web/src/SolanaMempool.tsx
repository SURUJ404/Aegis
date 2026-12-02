import { useCallback, useEffect, useState } from "react";
import { fetchSolanaMempool, type SolanaMempoolSnapshot, type SolanaTransaction } from "./api";

interface Props {
  onBack: () => void;
  onUnauthorized: () => void;
  demo?: boolean;
}

const shortSignature = (signature: string) => `${signature.slice(0, 10)}…${signature.slice(-8)}`;

function demoSnapshot(): SolanaMempoolSnapshot {
  const now = Date.now();
  return {
    configured: true,
    connected: true,
    token_configured: false,
    status: "demo",
    source: "Simulated demo transactions",
    commitment: "demo data; not a live validator feed",
    latest_slot: 312_450_120,
    observed_count: 3,
    program_filters: [],
    transactions: [
      {
        signature: "DEMO-SIG-9F1A-TRANSFER",
        slot: 312_450_120,
        seen_at_ms: now - 900,
        execution_status: "processed",
        fee_lamports: 5_000,
        account_count: 4,
        program_ids: ["DEMO-SYSTEM-PROGRAM"],
      },
      {
        signature: "DEMO-SIG-44BC-SWAP",
        slot: 312_450_119,
        seen_at_ms: now - 2_400,
        execution_status: "processed",
        fee_lamports: 10_000,
        account_count: 8,
        program_ids: ["DEMO-AMM-PROGRAM", "DEMO-TOKEN-PROGRAM"],
      },
      {
        signature: "DEMO-SIG-2A7D-FAILED",
        slot: 312_450_118,
        seen_at_ms: now - 4_100,
        execution_status: "failed",
        fee_lamports: 5_000,
        account_count: 6,
        program_ids: ["DEMO-TOKEN-PROGRAM"],
      },
    ],
  };
}

function seenAt(timestamp: number): string {
  return new Date(timestamp).toLocaleTimeString("en-US", { hour12: false });
}

export default function SolanaMempool({ onBack, onUnauthorized, demo = false }: Props) {
  const [snapshot, setSnapshot] = useState<SolanaMempoolSnapshot | null>(null);
  const [filter, setFilter] = useState("");
  const [error, setError] = useState("");

  const refresh = useCallback(async () => {
    if (demo) {
      setSnapshot(demoSnapshot());
      setError("");
      return;
    }
    try {
      setSnapshot(await fetchSolanaMempool());
      setError("");
    } catch (reason) {
      const message = reason instanceof Error ? reason.message : String(reason);
      setError(message);
      if (message.includes("401")) onUnauthorized();
    }
  }, [demo, onUnauthorized]);

  useEffect(() => {
    void refresh();
    if (demo) return;
    const timer = window.setInterval(() => void refresh(), 1000);
    return () => window.clearInterval(timer);
  }, [demo, refresh]);

  const transactions = snapshot?.transactions ?? [];
  const visibleTransactions = filter.trim()
    ? transactions.filter((transaction) => {
        const needle = filter.trim().toLowerCase();
        return transaction.signature.toLowerCase().includes(needle)
          || transaction.program_ids.some((program) => program.toLowerCase().includes(needle));
      })
    : transactions;
  const status = snapshot?.status ?? "connecting";

  return (
    <div className="app engine-app solana-terminal mempool-terminal">
      <header className="engine-header">
        <div className="engine-brand">
          <div className="brand-mark">A</div>
          <div><h1>Aegis</h1><span>SOLANA MEMPOOL</span></div>
        </div>
        <div className="solana-heading">
          <span className="solana-symbol">SOLANA</span>
          <span className={`mode-badge${demo ? " sim" : ""}`}>{demo ? "DEMO DATA" : "MONITOR ONLY"}</span>
        </div>
        <div className="engine-status">
          <span className={`status-chip${snapshot?.connected ? " online" : ""}`}><i />{status.replace(/_/g, " ").toUpperCase()}</span>
          {snapshot?.latest_slot != null && <span className="status-chip">Processed slot {snapshot.latest_slot}</span>}
        </div>
        <button className="btn solana-back" onClick={onBack}>Back to engine</button>
      </header>

      <div className="solana-source">
        {demo
          ? "Simulated transaction samples for the dashboard demo. These are not real signatures or a live validator feed."
          : "Yellowstone Geyser processed transaction stream. Solana does not expose a public global mempool; these transactions are observed at the provider’s processed stage, not guaranteed pending or pre-execution."}
        {!demo && snapshot?.configured && <span className="solana-auth-status">
          Provider token: {snapshot.token_configured ? "configured (value hidden)" : "not set; required only if your provider requires authentication"}
        </span>}
      </div>
      {error && <div className="solana-message" role="status">{error}</div>}
      {snapshot?.last_error && <div className="solana-message" role="status">{snapshot.last_error}</div>}

      <section className="mempool-summary">
        <div className="panel mempool-stat"><span>Transactions observed</span><strong className="num">{snapshot?.observed_count?.toLocaleString() ?? "—"}</strong><small>{demo ? "Illustrative sample rows; no live feed" : "Unique signatures since this engine process started"}</small></div>
        <div className="panel mempool-stat"><span>Latest processed slot</span><strong className="num">{snapshot?.latest_slot?.toLocaleString() ?? "—"}</strong><small>{demo ? "Static sample slot" : "Slot updates from the configured provider"}</small></div>
        <div className="panel mempool-stat"><span>Program filter</span><strong>{demo ? "Demo rows" : snapshot?.program_filters.length ? `${snapshot.program_filters.length} programs` : "All non-vote"}</strong><small>{demo ? "No provider connection in demo mode" : snapshot?.program_filters.length ? "Provider subscription is filtered" : "Broad provider transaction subscription"}</small></div>
      </section>

      <main className="panel mempool-panel">
        <div className="mempool-heading">
          <div><span className="eyebrow">TRANSACTION ACTIVITY</span><h2>Recent observed transactions</h2></div>
          <label className="mempool-search">Filter signatures or programs<input value={filter} onChange={(event) => setFilter(event.target.value)} placeholder="Search..." /></label>
        </div>
        {visibleTransactions.length ? (
          <div className="mempool-table-wrap">
            <table className="mempool-table">
              <thead><tr><th>Seen</th><th>Signature</th><th>Slot</th><th>Status</th><th>Fee</th><th>Accounts</th><th>Programs</th></tr></thead>
              <tbody>{visibleTransactions.map((transaction) => (
                <TransactionRow key={transaction.signature} transaction={transaction} />
              ))}</tbody>
            </table>
          </div>
        ) : (
          <div className="mempool-empty">
            {filter.trim()
              ? "No transactions match the current filter."
              : snapshot?.configured
                ? "Waiting for transactions from the Yellowstone provider."
                : "Feed not configured. Set AEGIS_SOLANA_GEYSER_ENDPOINT and, if required by your provider, AEGIS_SOLANA_GEYSER_TOKEN in the engine environment, then restart it."}
          </div>
        )}
        <div className="mempool-footnote">
          {demo
            ? "Static illustrative rows only; not live Solana transactions."
            : snapshot?.program_filters.length
            ? <>Subscription is filtered to configured program IDs: {snapshot.program_filters.join(", ")}</>
            : "No program IDs are configured, so the provider is asked for all non-vote transactions. Provider limits may require a program filter."}
          {" "}No wallet, paper orders, swaps, or on-chain actions are available in this monitor.
        </div>
      </main>
    </div>
  );
}

function TransactionRow({ transaction }: { transaction: SolanaTransaction }) {
  return (
    <tr>
      <td className="num" data-label="Seen">{seenAt(transaction.seen_at_ms)}</td>
      <td data-label="Signature"><code title={transaction.signature}>{shortSignature(transaction.signature)}</code></td>
      <td className="num" data-label="Slot">{transaction.slot.toLocaleString()}</td>
      <td data-label="Status"><span className={`mempool-result ${transaction.execution_status}`}>{transaction.execution_status}</span></td>
      <td className="num" data-label="Fee">{transaction.fee_lamports == null ? "—" : `${transaction.fee_lamports.toLocaleString()} lamports`}</td>
      <td className="num" data-label="Accounts">{transaction.account_count}</td>
      <td className="mempool-programs" data-label="Programs">
        {transaction.program_ids.length ? transaction.program_ids.slice(0, 3).map((program) => (
          <code key={program} title={program}>{shortSignature(program)}</code>
        )) : "—"}
        {transaction.program_ids.length > 3 && <span>+{transaction.program_ids.length - 3}</span>}
      </td>
    </tr>
  );
}
