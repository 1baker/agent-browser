const sessions = "/api/baker/chromiumq/sessions";
const frameLimit = 1024 * 1024;

export type BakerSessionUpdate =
  | { state: "creating" | "starting" | "disconnected" | "ended" | "unauthorized" | "unknown" }
  | { state: "ready"; jpeg: string };

export function isBakerSessionAvailable(origin: string, configuredOrigin: string | undefined): boolean {
  return origin === configuredOrigin && origin.startsWith("https://");
}

function pause(ms: number, signal: AbortSignal): Promise<void> {
  if (signal.aborted) return Promise.resolve();
  return new Promise(resolve => {
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener("abort", done, { once: true });
  });
}

/** One explicit start, followed by read-only polling of the returned generation. */
export async function watchBakerSession(
  signal: AbortSignal,
  publish: (update: BakerSessionUpdate) => void,
  request = fetch,
  wait = pause,
): Promise<void> {
  function update(value: BakerSessionUpdate) {
    if (!signal.aborted) publish(value);
  }

  update({ state: "creating" });
  let generation: string;
  try {
    const response = await request(sessions, {
      method: "POST", mode: "same-origin", redirect: "error", cache: "no-store",
      signal: AbortSignal.any([signal, AbortSignal.timeout(50000)]),
    });
    if (!response.ok) {
      update({ state: "unauthorized" });
      return;
    }
    const receipt = await response.json();
    if (response.status !== 201 || typeof receipt?.generation_id !== "string"
      || !/^[0-9a-f]{32}$/.test(receipt.generation_id)) throw new Error("Invalid Baker receipt");
    generation = receipt.generation_id;
  } catch {
    update({ state: "unknown" });
    return;
  }

  update({ state: "starting" });
  let delay = 1000;
  while (!signal.aborted) {
    try {
      const response = await request(`${sessions}/${generation}/view`, {
        mode: "same-origin", redirect: "error", cache: "no-store",
        signal: AbortSignal.any([signal, AbortSignal.timeout(10000)]),
      });
      if (response.status === 404) {
        update({ state: "ended" });
        return;
      }
      if (!response.ok) throw new Error("Baker view unavailable");
      const view = await response.json();
      if (view?.generation !== generation) throw new Error("Unexpected Baker generation");
      if (view.state === "closed") {
        update({ state: "ended" });
        return;
      }
      if (view.state === "starting" && view.frame === null) {
        update({ state: "starting" });
      } else if (view.state === "ready" && view.frame?.mime === "image/jpeg"
        && typeof view.frame.data === "string" && view.frame.data.length <= frameLimit
        && /^[A-Za-z0-9+/]+={0,2}$/.test(view.frame.data)) {
        update({ state: "ready", jpeg: view.frame.data });
      } else {
        throw new Error("Invalid Baker view");
      }
      delay = 1000;
    } catch {
      update({ state: "disconnected" });
      delay = Math.min(8000, delay * 2);
    }
    if (!signal.aborted) await wait(delay, signal);
  }
}
