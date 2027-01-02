"use client";

import Link from "next/link";
import { useState, type FormEvent } from "react";
import { landing } from "@/components/site/landing";
import { type Lang, localePath } from "@/lib/i18n";
import s from "./cloud.module.css";
import {
  CONCURRENCIES,
  REGIONS,
  type Concurrency,
  type Region,
  type WaitlistEntry,
  type Workload,
  WORKLOADS,
  formatSummaryLines,
  validateSubmission,
  waitlistMailto,
} from "./waitlist.mjs";

const regionLabels: Record<Lang, Record<Region, string>> = {
  en: {
    tokyo: "Tokyo",
    "us-east": "US East",
    europe: "Europe",
    any: "No preference",
  },
  ja: {
    tokyo: "東京",
    "us-east": "米国東部",
    europe: "欧州",
    any: "指定なし",
  },
};

const workloadLabels: Record<Lang, Record<Workload, string>> = {
  en: {
    "coding-agents": "Coding agents",
    "desktop-browser": "Desktop & browser agents",
    "code-ci": "Untrusted code / CI",
    exploring: "Multiple / exploring",
  },
  ja: {
    "coding-agents": "コーディングエージェント",
    "desktop-browser": "デスクトップ・ブラウザ",
    "code-ci": "任意コード実行・CI",
    exploring: "複数用途・検証中",
  },
};

export function WaitlistForm({ lang }: { lang: Lang }) {
  const ja = lang === "ja";
  const [region, setRegion] = useState<Region>(ja ? "tokyo" : "us-east");
  const [workload, setWorkload] = useState<Workload>("coding-agents");
  const [concurrency, setConcurrency] = useState<Concurrency>("1-5");
  const [status, setStatus] = useState<"idle" | "submitting" | "done" | "fallback">("idle");
  const [error, setError] = useState("");
  const [submitted, setSubmitted] = useState<WaitlistEntry | null>(null);
  const [copyState, setCopyState] = useState<"idle" | "copied">("idle");

  async function onSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    setError("");
    setCopyState("idle");

    const data = new FormData(event.currentTarget);
    const payload = {
      email: String(data.get("email") ?? ""),
      handle: String(data.get("handle") ?? ""),
      region,
      workload,
      concurrency,
      notes: String(data.get("notes") ?? ""),
      website: String(data.get("website") ?? ""),
      lang,
    };

    const checked = validateSubmission(payload);
    if (!checked.ok) {
      setError(ja ? "入力内容を確認してください。" : checked.error);
      return;
    }

    setStatus("submitting");
    try {
      const response = await fetch("/api/waitlist", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload),
      });
      const result = (await response.json().catch(() => ({}))) as {
        ok?: boolean;
        configured?: boolean;
        error?: string;
      };

      if (response.ok && result.ok) {
        setSubmitted(checked.spam ? null : checked.entry);
        setStatus("done");
        return;
      }

      if (response.status === 503 && result.configured === false && !checked.spam) {
        setSubmitted(checked.entry);
        setStatus("fallback");
        return;
      }

      setStatus("idle");
      setError(
        result.error ||
          (ja
            ? "送信に失敗しました。時間をおいて再度お試しください。"
            : "Could not submit your request. Please try again."),
      );
    } catch {
      setStatus("idle");
      setError(
        ja
          ? "ネットワークエラーが発生しました。接続を確認して再度お試しください。"
          : "Network error. Check your connection and try again.",
      );
    }
  }

  if (status === "done") {
    return (
      <div className={`${s.card} ${s.done}`} role="status">
        <p className={s.eyebrow}>{ja ? "登録完了" : "You're on the list"}</p>
        <h3>{ja ? "先行アクセスの登録を受け付けました。" : "We received your waitlist request."}</h3>
        <p>
          {ja
            ? "ご希望のリージョンと用途に合わせて順次ご案内します。待っている間も、手元のMacやLinuxでkumobaをそのまま試せます。"
            : "We'll reach out as early access opens for your region and workload. You can already run the same runtime locally on macOS or Linux."}
        </p>
        {submitted && <pre className={s.summary}>{formatSummaryLines(submitted).join("\n")}</pre>}
        <div className={s.links}>
          <Link href={localePath(lang, "/getting-started")}>
            {ja ? "ローカルで試す" : "Try kumoba locally"} →
          </Link>
          <button
            type="button"
            className={s.copyButton}
            onClick={() => {
              setStatus("idle");
              setSubmitted(null);
            }}
          >
            {ja ? "別の内容を登録" : "Submit another"}
          </button>
        </div>
      </div>
    );
  }

  return (
    <div className={s.card}>
      <form className={s.form} onSubmit={onSubmit} autoComplete="on">
        <label className={s.field}>
          {ja ? "メールアドレス" : "Email"}
          <input
            required
            type="email"
            name="email"
            autoComplete="email"
            placeholder="you@company.com"
            maxLength={160}
          />
        </label>

        <label className={s.field}>
          {ja ? "会社名またはGitHub（任意）" : "Company or GitHub (optional)"}
          <input name="handle" autoComplete="organization" placeholder="@handle" maxLength={100} />
        </label>

        <fieldset className={`${s.fieldGroup} ${s.wide}`}>
          <legend>{ja ? "希望リージョン" : "Preferred region"}</legend>
          <div className={s.pills}>
            {REGIONS.map((item) => (
              <button
                key={item}
                type="button"
                className={s.pill}
                aria-pressed={region === item}
                onClick={() => setRegion(item)}
              >
                {regionLabels[lang][item]}
              </button>
            ))}
          </div>
        </fieldset>

        <fieldset className={`${s.fieldGroup} ${s.wide}`}>
          <legend>{ja ? "主な用途" : "Primary workload"}</legend>
          <div className={s.pills}>
            {WORKLOADS.map((item) => (
              <button
                key={item}
                type="button"
                className={s.pill}
                aria-pressed={workload === item}
                onClick={() => setWorkload(item)}
              >
                {workloadLabels[lang][item]}
              </button>
            ))}
          </div>
        </fieldset>

        <fieldset className={`${s.fieldGroup} ${s.wide}`}>
          <legend>{ja ? "想定する同時実行数" : "Expected peak concurrent sandboxes"}</legend>
          <div className={s.pills}>
            {CONCURRENCIES.map((item) => (
              <button
                key={item}
                type="button"
                className={s.pill}
                aria-pressed={concurrency === item}
                onClick={() => setConcurrency(item)}
              >
                {item}
              </button>
            ))}
          </div>
        </fieldset>

        <label className={`${s.field} ${s.wide}`}>
          {ja ? "使いたい内容・要望（任意）" : "What do you want to run? (optional)"}
          <textarea
            name="notes"
            rows={3}
            maxLength={400}
            placeholder={
              ja
                ? "例: Claude Code向けの並列環境、ChromiumでのUIテストなど"
                : "e.g. parallel Claude Code runs, browser QA with live view, isolated evals"
            }
          />
        </label>

        <div className={s.honeypot} aria-hidden="true">
          <label>
            Website
            <input type="text" name="website" tabIndex={-1} autoComplete="off" />
          </label>
        </div>

        {error && (
          <p className={`${s.error} ${s.wide}`} role="alert">
            {error}
          </p>
        )}

        <div className={`${s.submitRow} ${s.wide}`}>
          <button className={landing.primary} type="submit" disabled={status === "submitting"}>
            {status === "submitting"
              ? ja
                ? "送信中..."
                : "Joining..."
              : ja
                ? "ウェイトリストに登録"
                : "Join waitlist"}{" "}
            →
          </button>
          <p className={s.hint}>
            {ja
              ? "機密情報や認証情報は入力しないでください。"
              : "No spam. Leave out credentials or private data."}
          </p>
        </div>
      </form>

      {status === "fallback" && submitted && (
        <div className={s.fallback} role="status">
          <p>
            {ja
              ? "自動受付がまだ設定されていないため、下のボタンからメールで登録できます。"
              : "Automated signup isn't enabled on this preview yet. Send your details by email or copy them below."}
          </p>
          <pre className={s.summary}>{formatSummaryLines(submitted).join("\n")}</pre>
          <div className={s.submitRow}>
            <a className={landing.primary} href={waitlistMailto(submitted)}>
              {ja ? "メールで送信" : "Open email app"} ↗
            </a>
            <button
              type="button"
              className={s.copyButton}
              onClick={async () => {
                try {
                  await navigator.clipboard.writeText(formatSummaryLines(submitted).join("\n"));
                  setCopyState("copied");
                } catch {
                  setCopyState("idle");
                }
              }}
            >
              {copyState === "copied" ? (ja ? "コピー済み" : "Copied") : ja ? "内容をコピー" : "Copy details"}
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
