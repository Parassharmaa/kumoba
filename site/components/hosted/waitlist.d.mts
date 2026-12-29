export type Region = "tokyo" | "us-east" | "europe" | "any";
export type Workload = "coding-agents" | "desktop-browser" | "code-ci" | "exploring";
export type Concurrency = "1-5" | "5-20" | "20-100" | "100+";
export type WaitlistLang = "en" | "ja";

export interface WaitlistEntry {
  email: string;
  handle: string;
  region: Region;
  workload: Workload;
  concurrency: Concurrency;
  notes: string;
  lang: WaitlistLang;
  submittedAt: string;
}

export type ValidationResult =
  | { ok: false; error: string }
  | { ok: true; spam: true }
  | { ok: true; spam: false; entry: WaitlistEntry };

export const REGIONS: readonly Region[];
export const WORKLOADS: readonly Workload[];
export const CONCURRENCIES: readonly Concurrency[];
export const LANGS: readonly WaitlistLang[];
export const WAITLIST_EMAIL: string;

export function validateSubmission(raw: unknown): ValidationResult;
export function formatSummaryLines(entry: WaitlistEntry): string[];
export function formatWebhookPayload(entry: WaitlistEntry): Record<string, unknown>;
export function formatNotionPayload(databaseId: string, entry: WaitlistEntry): Record<string, unknown>;
export function formatResendPayload(from: string, to: string, entry: WaitlistEntry): Record<string, unknown>;
export function waitlistMailto(entry: WaitlistEntry): string;
