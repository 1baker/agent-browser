"use client";

import { useEffect, useRef, useState, type ReactNode } from "react";
import { isBakerSessionAvailable, watchBakerSession, type BakerSessionUpdate } from "@/lib/baker-session";

const messages = {
  creating: "Starting Baker session…",
  starting: "Waiting for the Baker session…",
  ready: "Baker session ready",
  disconnected: "Baker session view disconnected. Reconnecting…",
  ended: "Baker session ended",
  unauthorized: "Not authorized to start a Baker session",
  unknown: "The Baker session start outcome is unknown.",
};

export function BakerSession({ children }: { children: ReactNode }) {
  const [available, setAvailable] = useState(false);
  const [view, setView] = useState<BakerSessionUpdate | null>(null);
  const active = useRef<AbortController | null>(null);

  useEffect(() => {
    setAvailable(isBakerSessionAvailable(
      window.location.origin,
      process.env.NEXT_PUBLIC_AGENT_BROWSER_AUTHELIA_ORIGIN,
    ));
    return () => active.current?.abort();
  }, []);

  if (!available) return children;

  const watching = view?.state === "starting" || view?.state === "ready" || view?.state === "disconnected";
  function start() {
    if (active.current) return;
    const controller = new AbortController();
    active.current = controller;
    void watchBakerSession(controller.signal, setView).finally(() => {
      if (active.current === controller) active.current = null;
    });
  }

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex flex-wrap items-center gap-3 border-b px-3 py-2">
        <button
          type="button"
          className="rounded border px-3 py-1 disabled:opacity-50"
          onClick={start}
          disabled={watching || view?.state === "creating" || view?.state === "unknown"}
        >
          Start Baker session
        </button>
        {view && <span role="status">{messages[view.state]}</span>}
      </div>
      <div className="min-h-0 flex-1 overflow-auto">
        {view?.state === "ready" ? (
          // This private screenshot is already delivered as bounded JPEG bytes.
          // eslint-disable-next-line @next/next/no-img-element
          <img className="mx-auto h-full max-w-full object-contain" src={`data:image/jpeg;base64,${view.jpeg}`} alt="Baker session view" />
        ) : !watching ? children : null}
      </div>
    </div>
  );
}
