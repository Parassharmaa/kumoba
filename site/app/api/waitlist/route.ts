import { NextResponse } from "next/server";
import {
  WAITLIST_EMAIL,
  formatNotionPayload,
  formatResendPayload,
  formatWebhookPayload,
  validateSubmission,
} from "@/components/hosted/waitlist.mjs";

const MAX_BYTES = 8192;
const WINDOW_MS = 10 * 60 * 1000;
const MAX_PER_WINDOW = 5;
const TIMEOUT_MS = 8000;

const hits = new Map<string, number[]>();

function clientIp(request: Request): string {
  const forwarded = request.headers.get("x-forwarded-for");
  if (forwarded) return forwarded.split(",")[0]?.trim() || "unknown";
  return request.headers.get("x-real-ip")?.trim() || "unknown";
}

function isRateLimited(ip: string, now: number): boolean {
  const recent = (hits.get(ip) ?? []).filter((at) => now - at < WINDOW_MS);
  if (recent.length >= MAX_PER_WINDOW) {
    hits.set(ip, recent);
    return true;
  }
  recent.push(now);
  hits.set(ip, recent);
  if (hits.size > 1000) {
    for (const [key, times] of hits) {
      if (times.every((at) => now - at >= WINDOW_MS)) hits.delete(key);
    }
  }
  return false;
}

async function postJson(url: string, headers: Record<string, string>, body: unknown): Promise<boolean> {
  const response = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json", ...headers },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(TIMEOUT_MS),
  });
  return response.ok;
}

export async function POST(request: Request) {
  const raw = await request.text();
  if (raw.length > MAX_BYTES) {
    return NextResponse.json({ ok: false, error: "Request body is too large." }, { status: 413 });
  }

  let body: unknown;
  try {
    body = JSON.parse(raw);
  } catch {
    return NextResponse.json({ ok: false, error: "Invalid JSON." }, { status: 400 });
  }

  const checked = validateSubmission(body);
  if (!checked.ok) {
    return NextResponse.json({ ok: false, error: checked.error }, { status: 400 });
  }
  if (checked.spam) {
    return NextResponse.json({ ok: true });
  }

  if (isRateLimited(clientIp(request), Date.now())) {
    return NextResponse.json({ ok: false, error: "Too many requests. Try again later." }, { status: 429 });
  }

  const entry = checked.entry;
  const tasks: Promise<boolean>[] = [];

  const webhookUrl = process.env.WAITLIST_WEBHOOK_URL?.trim();
  if (webhookUrl) {
    tasks.push(postJson(webhookUrl, {}, formatWebhookPayload(entry)));
  }

  const notionToken = process.env.NOTION_TOKEN?.trim();
  const notionDb = process.env.NOTION_WAITLIST_DATABASE_ID?.trim();
  if (notionToken && notionDb) {
    tasks.push(
      postJson(
        "https://api.notion.com/v1/pages",
        {
          authorization: `Bearer ${notionToken}`,
          "notion-version": "2022-06-28",
        },
        formatNotionPayload(notionDb, entry),
      ),
    );
  }

  const resendKey = process.env.RESEND_API_KEY?.trim();
  if (resendKey) {
    const from = process.env.WAITLIST_FROM_EMAIL?.trim() || "Kumoba Waitlist <onboarding@resend.dev>";
    const to = process.env.WAITLIST_TO_EMAIL?.trim() || WAITLIST_EMAIL;
    tasks.push(
      postJson(
        "https://api.resend.com/emails",
        { authorization: `Bearer ${resendKey}` },
        formatResendPayload(from, to, entry),
      ),
    );
  }

  if (tasks.length === 0) {
    return NextResponse.json({ ok: false, configured: false }, { status: 503 });
  }

  const results = await Promise.allSettled(tasks);
  const delivered = results.some((result) => result.status === "fulfilled" && result.value);
  if (!delivered) {
    return NextResponse.json({ ok: false, error: "Could not record submission." }, { status: 502 });
  }

  return NextResponse.json({ ok: true });
}
