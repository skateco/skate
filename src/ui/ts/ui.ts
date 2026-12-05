// Client code for `skate ui` (openspec change `web-ui-detail-logs`, design D5): the
// connection indicator and the log view. Pages work without it, apart from those two.
// No HTML is built from data: everything received is added as text.

// --- Connection indicator ---------------------------------------------------------------

// htmx's SSE extension fires these on the element carrying `sse-connect`, the body.
document.addEventListener("htmx:sseOpen", () => document.body.classList.remove("offline"));
document.addEventListener("htmx:sseError", () => document.body.classList.add("offline"));

// --- Log view ---------------------------------------------------------------------------
// Logs stream only once the user asks with "Show logs", and stop again on "Hide logs".

interface LogChunk {
  node: string;
  stream: "Stdout" | "Stderr";
  text: string;
}

interface LogEnd {
  errors: { node: string; error: string }[];
}

/** Lines kept on screen, and for download; older ones are dropped. */
const MAX_LINES = 20000;

class LogView {
  private abort: AbortController | null = null;
  private paused = false;
  /** Lines that arrived while paused, shown on resume. */
  private held: HTMLElement[] = [];
  /** Each node's and stream's unfinished last line. */
  private partial = new Map<string, string>();
  /** Lines received, as `node  line`, for download. */
  private received: string[] = [];

  private readonly output: HTMLElement;
  private readonly panel: HTMLElement;
  private readonly toggle: HTMLButtonElement;
  private readonly tail: HTMLSelectElement;
  private readonly pauseButton: HTMLButtonElement;
  private readonly status: HTMLElement;

  constructor(private readonly root: HTMLElement) {
    this.output = this.part<HTMLElement>("[data-output]");
    this.panel = this.part<HTMLElement>("[data-panel]");
    this.toggle = this.part<HTMLButtonElement>("[data-toggle]");
    this.tail = this.part<HTMLSelectElement>("[data-tail]");
    this.pauseButton = this.part<HTMLButtonElement>("[data-pause]");
    this.status = this.part<HTMLElement>("[data-status]");
    this.toggle.addEventListener("click", () => (this.panel.hidden ? this.open() : this.close()));
    this.tail.addEventListener("change", () => this.start());
    this.pauseButton.addEventListener("click", () => this.togglePause());
    this.part<HTMLButtonElement>("[data-download]").addEventListener("click", () =>
      this.download(),
    );
    this.root.hidden = false;
  }

  /** Shows the view and starts streaming. */
  private open(): void {
    this.panel.hidden = false;
    this.toggle.textContent = "Hide logs";
    this.toggle.setAttribute("aria-expanded", "true");
    this.start();
  }

  /** Stops streaming and hides the view. */
  private close(): void {
    this.stop();
    this.panel.hidden = true;
    this.toggle.textContent = "Show logs";
    this.toggle.setAttribute("aria-expanded", "false");
  }

  private part<T extends HTMLElement>(selector: string): T {
    const el = this.root.querySelector<T>(selector);
    if (!el) throw new Error(`log view is missing ${selector}`);
    return el;
  }

  /** (Re)opens the stream with the chosen tail, clearing what was shown. */
  start(): void {
    this.stop();
    this.output.replaceChildren();
    this.held = [];
    this.partial.clear();
    this.received = [];
    this.setPaused(false);
    const abort = new AbortController();
    this.abort = abort;
    this.say("Connecting…");
    void this.read(`${this.root.dataset.logs}?tail=${this.tail.value}`, abort.signal);
  }

  /** Closes the stream, which ends it on the server and the nodes. */
  stop(): void {
    this.abort?.abort();
    this.abort = null;
  }

  private async read(url: string, signal: AbortSignal): Promise<void> {
    try {
      const res = await fetch(url, { headers: { Accept: "text/event-stream" }, signal });
      if (!res.ok || !res.body) {
        this.say(`Can't stream logs: ${(await res.text()) || res.statusText}`, true);
        return;
      }
      this.say("Following");
      const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
      let buffer = "";
      for (;;) {
        const { value, done } = await reader.read();
        if (done) break;
        buffer += value;
        // events end with a blank line
        let end: number;
        while ((end = buffer.indexOf("\n\n")) >= 0) {
          this.event(buffer.slice(0, end));
          buffer = buffer.slice(end + 2);
        }
      }
      if (this.abort?.signal === signal) this.say("The stream ended.", true);
    } catch (e) {
      if (!signal.aborted) this.say(`The stream broke off: ${String(e)}`, true);
    }
  }

  /** Handles one server-sent event: `event:` and `data:` lines; `:` lines are keep-alives. */
  private event(frame: string): void {
    let name = "message";
    const data: string[] = [];
    for (const line of frame.split("\n")) {
      if (line.startsWith("event:")) name = line.slice(6).trim();
      else if (line.startsWith("data:")) data.push(line.slice(5).replace(/^ /, ""));
    }
    if (data.length === 0) return;
    if (name === "log") this.chunk(JSON.parse(data.join("\n")) as LogChunk);
    else if (name === "end") this.end(JSON.parse(data.join("\n")) as LogEnd);
  }

  private chunk(c: LogChunk): void {
    const key = `${c.node}\u0000${c.stream}`;
    const lines = ((this.partial.get(key) ?? "") + c.text).split("\n");
    this.partial.set(key, lines.pop() ?? "");
    for (const line of lines) this.line(c.node, c.stream, line);
  }

  private end(e: LogEnd): void {
    for (const [key, rest] of this.partial) {
      const [node, stream] = key.split("\u0000");
      if (rest) this.line(node, stream as LogChunk["stream"], rest);
    }
    this.partial.clear();
    this.stop();
    const failed = e.errors.map((x) => (x.node ? `${x.node}: ${x.error}` : x.error));
    this.say(failed.length ? `The stream ended. ${failed.join("; ")}` : "The stream ended.", failed.length > 0);
  }

  private line(node: string, stream: LogChunk["stream"], text: string): void {
    this.received.push(`${node}  ${text}`);
    if (this.received.length > MAX_LINES) this.received.shift();
    const el = document.createElement("div");
    el.className = stream === "Stderr" ? "line stderr" : "line";
    const from = document.createElement("span");
    from.className = "node";
    from.textContent = node;
    el.append(from, document.createTextNode(text));
    if (this.paused) this.held.push(el);
    else this.show([el]);
  }

  private show(lines: HTMLElement[]): void {
    const o = this.output;
    const atBottom = o.scrollHeight - o.scrollTop - o.clientHeight < 40;
    o.append(...lines);
    while (o.childElementCount > MAX_LINES) o.firstElementChild?.remove();
    if (atBottom || lines.length > 1) o.scrollTop = o.scrollHeight;
  }

  private togglePause(): void {
    this.setPaused(!this.paused);
  }

  private setPaused(paused: boolean): void {
    this.paused = paused;
    this.pauseButton.textContent = paused ? "Resume" : "Pause";
    this.pauseButton.setAttribute("aria-pressed", String(paused));
    if (!paused && this.held.length) {
      const held = this.held;
      this.held = [];
      this.show(held);
    }
  }

  private download(): void {
    const name = (this.root.dataset.logs ?? "logs").split("/").pop() || "logs";
    const url = URL.createObjectURL(
      new Blob([this.received.join("\n") + "\n"], { type: "text/plain" }),
    );
    const a = document.createElement("a");
    a.href = url;
    a.download = `${decodeURIComponent(name)}.log`;
    a.click();
    URL.revokeObjectURL(url);
  }

  private say(text: string, problem = false): void {
    this.status.textContent = text;
    this.status.classList.toggle("problem", problem);
  }
}

const views = new Map<HTMLElement, LogView>();

/** Starts a view on each `[data-logs]` element in `root` that doesn't have one. */
function startViews(root: ParentNode): void {
  const found = root instanceof HTMLElement && root.matches("[data-logs]") ? [root] : [];
  found.push(...root.querySelectorAll<HTMLElement>("[data-logs]"));
  for (const el of found) if (!views.has(el)) views.set(el, new LogView(el));
}

/** Stops the views whose element left the page, as boosted navigation swaps the body. */
function stopDetachedViews(): void {
  for (const [el, view] of views) {
    if (!el.isConnected) {
      view.stop();
      views.delete(el);
    }
  }
}

startViews(document);
document.addEventListener("htmx:load", (e) => {
  const elt = (e as CustomEvent<{ elt?: HTMLElement }>).detail?.elt;
  if (elt) startViews(elt);
});
new MutationObserver(stopDetachedViews).observe(document.body, {
  childList: true,
  subtree: true,
});
window.addEventListener("pagehide", () => {
  for (const view of views.values()) view.stop();
});

// Actions (openspec change web-ui-actions): bring the confirm step or the outcome into
// view, with focus on what to do next, so a keyboard user lands on it.
document.addEventListener("htmx:afterSwap", (e) => {
  const target = (e as CustomEvent<{ target?: HTMLElement }>).detail?.target;
  if (target?.id !== "action-panel") return;
  target.scrollIntoView({ block: "nearest" });
  const next = target.querySelector<HTMLElement>("input[name=confirm], button, a");
  next?.focus();
});
