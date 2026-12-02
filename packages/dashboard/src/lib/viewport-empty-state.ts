export type ViewportEmptyState = { title: string; hint?: string };

/**
 * Text shown when the viewport has no frame. `browserConnected` reports whether
 * the selected session lane holds a live CDP client, not whether any browser
 * exists, so the message names the session instead of implying the browser is gone.
 */
export function viewportEmptyState(input: {
  streamConnected: boolean;
  browserConnected: boolean;
  engine: string;
  sessionName: string | null | undefined;
  screencastEngines: ReadonlySet<string>;
}): ViewportEmptyState {
  const session = input.sessionName ? `session "${input.sessionName}"` : "this session";
  if (!input.streamConnected) {
    return {
      title: `Not connected to ${session}'s stream`,
      hint: "Check that the session's daemon is running, then reconnect.",
    };
  }
  if (!input.browserConnected) {
    return {
      title: `No browser attached to ${session}`,
      hint: "A retained browser that is still running may need owner admission to this session (see Sessions docs).",
    };
  }
  return input.screencastEngines.has(input.engine)
    ? { title: "Waiting for frames..." }
    : { title: `Screencast not available for ${input.engine}` };
}
