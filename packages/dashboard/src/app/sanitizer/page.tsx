"use client";

import Link from "next/link";
import { useCallback, useEffect, useState } from "react";
import {
  ConfiguredRulesTable,
  SanitizerTables,
  Timestamp,
  type ConfiguredSanitizerRule,
  type Refusal,
  type SanitizerStats,
} from "./sanitizer-tables";
import { Button } from "@/components/ui/button";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
  AlertDialogTrigger,
} from "@/components/ui/alert-dialog";
import {
  decideSanitizerSuggestion,
  fetchConfiguredSanitizerRules,
  fetchSanitizerStats,
  updateSanitizerRule,
  type SanitizerRuleAction,
  type SanitizerSuggestionDecision,
} from "@/lib/dashboard-api";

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
  const [rules, setRules] = useState<ConfiguredSanitizerRule[] | null>(null);
  const [rulesError, setRulesError] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [decisionError, setDecisionError] = useState("");
  const [deciding, setDeciding] = useState(false);

  const refreshStats = useCallback(async () => {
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
    }
  }, []);

  const refreshRules = useCallback(async () => {
    setRulesError("");
    try {
      const response = await fetchConfiguredSanitizerRules();
      if (response.status === 401) {
        setRules(null);
        return;
      }
      if (!response.ok) throw new Error();
      const result = (await response.json()) as { rules: ConfiguredSanitizerRule[] };
      setRules(result.rules);
    } catch {
      setRules(null);
      setRulesError("Configured rules are unavailable. Try refreshing.");
    }
  }, []);

  const refresh = useCallback(async () => {
    setLoading(true);
    try {
      await Promise.all([refreshStats(), refreshRules()]);
    } finally {
      setLoading(false);
    }
  }, [refreshStats, refreshRules]);

  useEffect(() => { void refresh(); }, [refresh]);

  async function decide(id: string, decision: SanitizerSuggestionDecision) {
    setDeciding(true);
    setDecisionError("");
    try {
      const response = await decideSanitizerSuggestion(id, decision);
      if (response.ok) {
        await refresh();
      } else if (response.status === 404) {
        await refresh();
        setDecisionError("This suggestion is no longer available.");
      } else {
        setDecisionError(response.status === 401 || response.status === 403
          ? "Sign in as a superuser on the local dashboard to review suggestions."
          : response.status === 422
            ? "The sanitizer configuration is invalid. The suggestion is still pending."
            : "The suggestion could not be updated. Refresh before trying again.");
      }
    } catch {
      setDecisionError("The suggestion could not be updated. Refresh before trying again.");
    } finally {
      setDeciding(false);
    }
  }

  async function changeRule(id: string, action: SanitizerRuleAction) {
    setDeciding(true);
    setDecisionError("");
    try {
      const response = await updateSanitizerRule(id, action);
      if (response.ok) {
        await refresh();
      } else if (response.status === 409) {
        await refreshRules();
        setDecisionError("The rule changed. Review the refreshed list before trying again.");
      } else {
        setDecisionError(response.status === 401 || response.status === 403
          ? "Sign in as a superuser on the local dashboard to change rules."
          : response.status === 422
            ? "The resulting sanitizer configuration is invalid."
            : "The rule could not be updated. Refresh before trying again.");
      }
    } catch {
      setDecisionError("The rule could not be updated. Refresh before trying again.");
    } finally {
      setDeciding(false);
    }
  }

  const configuredRules = rules && (
    <ConfiguredRulesTable rules={rules} actions={(rule) => (
      <div className="flex flex-wrap gap-2">
        <Button variant="outline" size="sm" disabled={loading || deciding}
          onClick={() => void changeRule(rule.id, rule.enabled ? "disable" : "enable")}>
          {rule.enabled ? "Disable" : "Enable"}
        </Button>
        <AlertDialog>
          <AlertDialogTrigger asChild>
            <Button variant="outline" size="sm" disabled={loading || deciding}>Delete</Button>
          </AlertDialogTrigger>
          <AlertDialogContent>
            <AlertDialogHeader>
              <AlertDialogTitle>Delete this rule?</AlertDialogTitle>
              <AlertDialogDescription>
                The configured rule will be removed from future observations.
              </AlertDialogDescription>
            </AlertDialogHeader>
            <AlertDialogFooter>
              <AlertDialogCancel>Cancel</AlertDialogCancel>
              <AlertDialogAction disabled={loading || deciding}
                onClick={() => void changeRule(rule.id, "delete")}>Delete rule</AlertDialogAction>
            </AlertDialogFooter>
          </AlertDialogContent>
        </AlertDialog>
      </div>
    )} />
  );

  return (
    <main className="mx-auto grid max-w-4xl gap-7 px-5 py-8 sm:px-8" aria-busy={loading}>
      <header className="grid gap-3">
        <Link href="/service" className="w-fit text-sm text-muted-foreground underline-offset-4 hover:underline">
          Back to Service
        </Link>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <h1 className="text-2xl font-semibold tracking-tight">Sanitizer</h1>
          <Button variant="outline" onClick={() => void refresh()} disabled={loading || deciding}>Refresh</Button>
        </div>
        <p className="text-sm font-medium">This Agent Browser runtime host</p>
        <p className="max-w-2xl text-sm text-muted-foreground">
          Counts cover command output, page HTML, screenshots, snapshot text,
          screenshot labels, and diagnostics.
        </p>
      </header>

      {error && <p role="alert" className="text-sm text-destructive">{error}</p>}
      {decisionError && <p role="alert" className="text-sm text-destructive">{decisionError}</p>}
      {loading && !stats && <p role="status" className="text-sm text-muted-foreground">Loading statistics…</p>}
      {stats && (
        <SanitizerTables stats={stats} suggestionActions={(id) => (
          <div className="flex flex-wrap gap-2">
            <AlertDialog>
              <AlertDialogTrigger asChild>
                <Button variant="outline" size="sm" disabled={loading || deciding}>Approve</Button>
              </AlertDialogTrigger>
              <AlertDialogContent>
                <AlertDialogHeader>
                  <AlertDialogTitle>Approve this suggestion?</AlertDialogTitle>
                  <AlertDialogDescription>
                    Future observations will redact this value across all sites.
                  </AlertDialogDescription>
                </AlertDialogHeader>
                <AlertDialogFooter>
                  <AlertDialogCancel>Cancel</AlertDialogCancel>
                  <AlertDialogAction onClick={() => void decide(id, "approve")}>Approve</AlertDialogAction>
                </AlertDialogFooter>
              </AlertDialogContent>
            </AlertDialog>
            <Button variant="outline" size="sm" disabled={loading || deciding}
              onClick={() => void decide(id, "reject")}>Reject</Button>
          </div>
        )} />
      )}
      {configuredRules}
      {rulesError && <p role="alert" className="text-sm text-destructive">{rulesError}</p>}

      {stats && (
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
      )}
    </main>
  );
}
