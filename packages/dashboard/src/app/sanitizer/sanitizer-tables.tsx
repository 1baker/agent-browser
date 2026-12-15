import type { ReactNode } from "react";

export type Refusal = {
  unix_ms: number;
  reason: "load_failed" | "inconclusive" | "failed" | "detector_unavailable"
    | "detector_unmaskable" | "suggestion_queue_error";
  detail?: string;
};

export type SanitizerStats = {
  since_unix_ms: number;
  rules: { index: number; placeholder: string; pattern_count: number; scope: string; source: "baseline" | "operator" }[];
  counts: number[];
  unattributed: number;
  refusals: Refusal[];
  suggestions?: { id: string; site: string; kind: string; count: number; last_ts: number }[];
};

export function Timestamp({ value }: { value: number }) {
  const date = new Date(value);
  return <time dateTime={date.toISOString()}>{date.toLocaleString()}</time>;
}

export function SanitizerTables({ stats, suggestionActions }: {
  stats: SanitizerStats;
  suggestionActions?: (id: string) => ReactNode;
}) {
  return (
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
                <th scope="col" className="px-4 py-3">Source</th>
                <th scope="col" className="px-4 py-3 text-right">Redactions</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-border">
              {stats.rules.map((rule) => (
                <tr key={rule.index}>
                  <th scope="row" className="px-4 py-3 font-mono font-medium">{rule.placeholder}</th>
                  <td className="px-4 py-3 tabular-nums">{rule.pattern_count}</td>
                  <td className="px-4 py-3">{rule.scope}</td>
                  <td className="px-4 py-3 capitalize">{rule.source}</td>
                  <td className="px-4 py-3 text-right tabular-nums">{stats.counts[rule.index]}</td>
                </tr>
              ))}
              <tr>
                <th scope="row" className="px-4 py-3 font-medium">Unattributed</th>
                <td colSpan={3} className="px-4 py-3 text-muted-foreground">Screenshot captures</td>
                <td className="px-4 py-3 text-right tabular-nums">{stats.unattributed}</td>
              </tr>
            </tbody>
          </table>
        </div>
        {stats.rules.length === 0 && (
          <p className="text-sm text-muted-foreground">No sanitizer configuration has loaded yet.</p>
        )}
      </section>

      <section className="grid gap-3" aria-labelledby="suggestions-heading">
        <h2 id="suggestions-heading" className="font-semibold">Suggested rules</h2>
        {stats.suggestions?.length ? (
          <div className="overflow-x-auto rounded-lg border border-border">
            <table className="w-full text-left text-sm" aria-labelledby="suggestions-heading">
              <thead className="border-b border-border bg-muted/40 text-muted-foreground">
                <tr>
                  <th scope="col" className="px-4 py-3">Site</th>
                  <th scope="col" className="px-4 py-3">Kind</th>
                  <th scope="col" className="px-4 py-3">Count</th>
                  <th scope="col" className="px-4 py-3">Last seen</th>
                  {suggestionActions && <th scope="col" className="px-4 py-3">Actions</th>}
                </tr>
              </thead>
              <tbody className="divide-y divide-border">
                {stats.suggestions.map((suggestion) => (
                  <tr key={suggestion.id}>
                    <th scope="row" className="px-4 py-3 font-medium">{suggestion.site}</th>
                    <td className="px-4 py-3">{suggestion.kind}</td>
                    <td className="px-4 py-3 tabular-nums">{suggestion.count}</td>
                    <td className="px-4 py-3"><Timestamp value={suggestion.last_ts} /></td>
                    {suggestionActions && <td className="px-4 py-3">{suggestionActions(suggestion.id)}</td>}
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : <p className="text-sm text-muted-foreground">No suggested rules recorded.</p>}
      </section>

    </>
  );
}

export type ConfiguredSanitizerRule = {
  id: string;
  placeholder: string;
  pattern_count: number;
  domain_count: number;
  enabled: boolean;
};

export function ConfiguredRulesTable({ rules, actions }: {
  rules: ConfiguredSanitizerRule[];
  actions: (rule: ConfiguredSanitizerRule) => ReactNode;
}) {
  return (
    <section className="grid gap-3" aria-labelledby="configured-rules-heading">
      <h2 id="configured-rules-heading" className="font-semibold">Rules</h2>
      {rules.length === 0 ? (
        <p className="text-sm text-muted-foreground">No configured rules.</p>
      ) : (
        <div className="overflow-x-auto rounded-lg border border-border">
          <table className="w-full text-left text-sm" aria-labelledby="configured-rules-heading">
            <thead className="border-b border-border bg-muted/40 text-muted-foreground">
              <tr>
                {["ID", "Placeholder", "Patterns", "Domains", "Status", "Actions"].map((label) => (
                  <th key={label} scope="col" className="px-4 py-3">{label}</th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-border">
              {rules.map((rule, index) => (
                <tr key={`${rule.id}-${index}`}>
                  <th scope="row" className="px-4 py-3 font-mono font-medium">{rule.id}</th>
                  <td className="px-4 py-3 font-mono">{rule.placeholder}</td>
                  <td className="px-4 py-3 tabular-nums">{rule.pattern_count}</td>
                  <td className="px-4 py-3 tabular-nums">
                    {rule.domain_count === 0 ? "0 (global)" : rule.domain_count}
                  </td>
                  <td className="px-4 py-3">{rule.enabled ? "Enabled" : "Disabled"}</td>
                  <td className="px-4 py-3">{actions(rule)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </section>
  );
}
