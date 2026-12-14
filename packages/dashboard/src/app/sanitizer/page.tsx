"use client";

import Link from "next/link";
import { useCallback, useEffect, useState } from "react";
import { SanitizerTables, Timestamp, type Refusal, type SanitizerStats } from "./sanitizer-tables";
import { Button } from "@/components/ui/button";
import { fetchSanitizerStats } from "@/lib/dashboard-api";

const refusalLabels: Record<Refusal["reason"], string> = {
  load_failed: "Sanitizer configuration could not be loaded",
  inconclusive: "Verification was inconclusive",
  failed: "Sanitization or verification failed",
  detector_unavailable: "Site detector unavailable",
  detector_unmaskable: "A detected value could not be masked",
  suggestion_queue_error: "Suggested rule could not be recorded",
};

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
          <SanitizerTables stats={stats} />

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
