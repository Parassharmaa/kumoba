import { z } from "zod";
import type { Api } from "./api.js";
import { withDeadline } from "./http.js";
import type { CallOptions } from "./types.js";

const tab = z.object({ id: z.string(), title: z.string(), url: z.string(), active: z.boolean() });
const element = z.object({
  index: z.number(),
  tag: z.string(),
  role: z.string(),
  text: z.string(),
  label: z.string(),
  href: z.string(),
  value: z.string(),
  disabled: z.boolean(),
  x: z.number(),
  y: z.number(),
  width: z.number(),
  height: z.number(),
});
const snapshot = z.object({
  tabId: z.string(),
  elements: z.array(element),
  truncated: z.boolean(),
});
const done = z.object({ ok: z.literal(true) });
const acted = done.extend({ tabId: z.string() });
export type BrowserTab = z.infer<typeof tab>;
export type BrowserSnapshot = z.infer<typeof snapshot>;
export type BrowserTarget = number | string;
type TabOptions = CallOptions & { tabId?: string };
function target(value: BrowserTarget) {
  return typeof value === "number" ? { index: value } : { selector: value };
}

/** Control the guest's Chromium instance started with kumoba-browse. */
export class Browser {
  private readonly base: string;
  private readonly api: Api;
  constructor(api: Api, id: string) {
    this.base = `/v1/sandboxes/${encodeURIComponent(id)}/browser/`;
    this.api = api;
  }
  private request<T>(
    schema: z.ZodType<T>,
    method: string,
    path: string,
    options?: CallOptions,
    json?: unknown
  ) {
    return withDeadline(options, (signal) =>
      this.api.http.json(schema, { method, path: this.base + path, signal, json })
    );
  }
  async tabs(options?: CallOptions): Promise<BrowserTab[]> {
    return (await this.request(z.object({ tabs: z.array(tab) }), "GET", "tabs", options)).tabs;
  }
  open(url: string, options?: CallOptions): Promise<BrowserTab> {
    return this.request(tab, "POST", "tabs", options, { url });
  }
  activate(tabId: string, options?: CallOptions) {
    return this.request(done, "POST", `tabs/${encodeURIComponent(tabId)}/activate`, options);
  }
  close(tabId: string, options?: CallOptions) {
    return this.request(done, "DELETE", `tabs/${encodeURIComponent(tabId)}`, options);
  }
  navigate(url: string, options?: TabOptions) {
    return this.request(acted, "POST", "navigate", options, { url, tabId: options?.tabId });
  }
  snapshot(options?: TabOptions): Promise<BrowserSnapshot> {
    const suffix =
      options?.tabId === undefined ? "" : `?tabId=${encodeURIComponent(options.tabId)}`;
    return this.request(snapshot, "GET", `snapshot${suffix}`, options);
  }
  /** Pass a one-based snapshot index or a CSS selector. */
  click(value: BrowserTarget, options?: TabOptions) {
    return this.request(acted, "POST", "click", options, {
      ...target(value),
      tabId: options?.tabId,
    });
  }
  type(
    value: BrowserTarget,
    text: string,
    options?: TabOptions & { clear?: boolean; submit?: boolean }
  ) {
    return this.request(acted, "POST", "type", options, {
      ...target(value),
      text,
      tabId: options?.tabId,
      clear: options?.clear,
      submit: options?.submit,
    });
  }
}
