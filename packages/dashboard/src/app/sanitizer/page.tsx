"use client";

import Link from "next/link";
import { useCallback, useEffect, useState } from "react";
import { Button } from "@/components/ui/button";
import { fetchSanitizerStats } from "@/lib/dashboard-api";

type Refusal = {
  unix_ms: number;
  reason: "load_failed" | "inconclusive" | "failed";
  detail?: string;
};

type SanitizerStats = {
  since_unix_ms: number;
  rules: { index: number; placeholder: string; pattern_count: number; scope: string }[];
  counts: number[];
  unattributed: number;
  refusals: Refusal[];
};

const refusalLabels: Record<Refusal["reason"], string> = {
  load_failed: "Sanitizer configuration could not be loaded",
  inconclusive: "Verification was inconclusive",
  failed: "Sanitization or verification failed",
};

function Timestamp({ value }: { value: number }) {
  const date = new Date(value);
  return <time dateTime={date.toISOString()}>{date.toLocaleString()}</time>;
}

export default function SanitizerPage() {
  const [stats, setStats] = useState<SanitizerStats | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");

  const refresh = useCallback(async () => {
    setLoading(true);
    setError("");
    try {
      const response = await fetchSanitizerStats();
      if (response.status === 401) {
        setStats(null);
        setError("Sign in from the Service dashboard to view sanitizer statistics.");
        return;
      }
      if (!response.ok) throw new Error();
      const result = (await response.json()) as { success: boolean; data?: SanitizerStats };
      if (!result.success || !result.data) throw new Error();
      setStats(result.data);
    } catch {
      setStats(null);
      setError("Sanitizer statistics are unavailable. Try refreshing.");
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => { void refresh(); }, [refresh]);

  return (
    <main className="mx-auto grid max-w-4xl gap-7 px-5 py-8 sm:px-8" aria-busy={loading}>
      <header className="grid gap-3">
        <Link href="/service" className="w-fit text-sm text-muted-foreground underline-offset-4 hover:underline">
          Back to Service
        </Link>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h1 className="text-2xl font-semibold tracking-tight">Sanitizer</h1>
          <Button variant="outline" onClick={() => void refresh()} disabled={loading}>Refresh</Button>
        </div>
        <p className="text-sm font-medium">This Agent Browser runtime host</p>
        <p className="max-w-2xl text-sm text-muted-foreground">
          Counts cover command output, page HTML, screenshots, snapshot text,
          screenshot labels, and diagnostics.
        </p>
      </header>

      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      {loading && !stats && <p role="status" className="text-sm text-muted-foreground">Loading statistics…</p>}
      {stats && (
        <>
          <section className="grid gap-3" aria-labelledby="redactions-heading">
            <div className="flex flex-wrap items-baseline justify-between gap-2">
              <h2 id="redactions-heading" className="font-semibold">Redactions</h2>
              {stats.since_unix_ms > 0 && (
                <p className="text-sm text-muted-foreground">Since <Timestamp value={stats.since_unix_ms} /></p>
              )}
            </div>
            <div className="overflow-x-auto rounded-lg border border-border">
              <table className="w-full text-left text-sm" aria-labelledby="redactions-heading">
                <thead className="border-b border-border bg-muted/40 text-muted-foreground">
                  <tr>
                    <th scope="col" className="px-4 py-3">Placeholder</th>
                    <th scope="col" className="px-4 py-3">Patterns</th>
                    <th scope="col" className="px-4 py-3">Scope</th>
                    <th scope="col" className="px-4 py-3 text-right">Redactions</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-border">
                  {stats.rules.map((rule) => (
                    <tr key={rule.index}>
                      <th scope="row" className="px-4 py-3 font-mono font-medium">{rule.placeholder}</th>
                      <td className="px-4 py-3 tabular-nums">{rule.pattern_count}</td>
                      <td className="px-4 py-3">{rule.scope}</td>
                      <td className="px-4 py-3 text-right tabular-nums">{stats.counts[rule.index]}</td>
                    </tr>
                  ))}
                  <tr>
                    <th scope="row" className="px-4 py-3 font-medium">Unattributed</th>
                    <td colSpan={2} className="px-4 py-3 text-muted-foreground">Screenshot captures</td>
                    <td className="px-4 py-3 text-right tabular-nums">{stats.unattributed}</td>
                  </tr>
                </tbody>
              </table>
            </div>
            {stats.rules.length === 0 && (
              <p className="text-sm text-muted-foreground">No sanitizer configuration has loaded yet.</p>
            )}
          </section>

          <section className="grid gap-3" aria-labelledby="blocked-heading">
            <h2 id="blocked-heading" className="font-semibold">Blocked outputs</h2>
            {stats.refusals.length === 0 ? (
              <p className="text-sm text-muted-foreground">No blocked outputs recorded.</p>
            ) : (
              <ul className="divide-y divide-border rounded-lg border border-border">
                {stats.refusals.slice().reverse().map((entry, index) => (
                  <li key={index} className="flex flex-wrap justify-between gap-2 px-4 py-3 text-sm">
                    <span>
                      {refusalLabels[entry.reason]}
                      {entry.detail && <code className="ml-2">{entry.detail}</code>}
                    </span>
                    <span className="text-muted-foreground"><Timestamp value={entry.unix_ms} /></span>
                  </li>
                ))}
              </ul>
            )}
          </section>
        </>
      )}
    </main>
  );
}
