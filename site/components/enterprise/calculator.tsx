"use client";

import { useState } from "react";
import type { Lang } from "@/lib/i18n";
import { draft, estimate, hours, hosts, exampleRates } from "./model.mjs";
import s from "./enterprise.module.css";

const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", maximumFractionDigits: 2 });

export function Calculator({ lang }: { lang: Lang }) {
  const ja = lang === "ja";
  const [choice, setChoice] = useState(1);
  const [base, setBase] = useState(7);
  const [peak, setPeak] = useState(14);
  const [burst, setBurst] = useState(146);
  const [extras, setExtras] = useState("17");
  const [prices, setPrices] = useState<Record<string, string>>({});
  const host = hosts[choice];
  const fields = [
    [host.type, ja ? host.type + " の時間単価" : host.type + " per hour", host.rate],
    ["gp3", ja ? "gp3（月額、GB単位）" : "gp3 per GB-month", exampleRates.gp3],
    [
      "throughput",
      ja ? "追加スループット（月額、MiB/秒単位）" : "Extra throughput per MiB/s-month",
      exampleRates.throughput,
    ],
    [
      "metrics",
      ja ? "メトリクス（月額、ホスト単位）" : "Metric requests per host-month",
      exampleRates.metrics,
    ],
  ] as const;
  const validPrice = (text: string) => text !== "" && Number(text) >= 0 && Number(text) <= 1000000;
  const ratesValid = fields.every(([key, , fallback]) => validPrice(prices[key] ?? String(fallback)));
  const valid = validPrice(extras) && ratesValid;
  const [rate, gp3, throughput, metricsPerHost] = fields.map(([key, , fallback]) =>
    Number(prices[key] ?? fallback),
  );
  const { min, max, compute, storage, metrics, total } = estimate(
    { ...host, rate },
    base,
    peak,
    burst,
    Number(extras),
    { gp3, throughput, metrics: metricsPerHost },
  );
  const summary = ja
    ? `AWS構成について相談したいです。\n${host.type}・通常${base}環境、ピーク時${peak}環境（毎月${burst}時間）。\n用途と導入予定時期：`
    : `I’d like to discuss an AWS deployment on ${host.type}.\n${base} baseline and ${peak} peak sandboxes for ${burst} peak hours per month.\nWorkload and timeline — `;
  const items = [
    [ja ? "ホストの計算料金" : "EC2 compute", compute],
    [ja ? "ディスクとスループット" : "gp3 storage & throughput", storage],
    [ja ? "メトリクスの概算" : "Estimated metrics", metrics],
    [ja ? "追加費用" : "Additional costs", Number(extras)],
  ] as const;
  function slider(
    title: string,
    value: number,
    change: (n: number) => void,
    low: number,
    high: number,
    disabled = false,
  ) {
    return (
      <label>
        <span>
          {title} <b>{value}</b>
        </span>
        <input
          type="range"
          min={low}
          max={high}
          value={value}
          disabled={disabled}
          onChange={(e) => change(Number(e.target.value))}
        />
      </label>
    );
  }
  return (
    <>
      <div className={s.presets} role="group" aria-label={ja ? "構成例" : "Example workloads"}>
        {[
          { name: ja ? "小規模" : "Small team", host: 0, base: 3, peak: 3, extra: "17" },
          { name: ja ? "変動負荷" : "Burst traffic", host: 1, base: 7, peak: 14, extra: "17" },
          { name: ja ? "複数ホスト" : "Larger fleet", host: 1, base: 14, peak: 21, extra: "29" },
          { name: ja ? "CPU重視のCI" : "CPU-heavy CI", host: 2, base: 7, peak: 14, extra: "17" },
        ].map((item) => (
          <button
            key={item.name}
            aria-pressed={
              choice === item.host &&
              base === item.base &&
              peak === item.peak &&
              extras === item.extra &&
              (base === peak || burst === 146)
            }
            type="button"
            onClick={() => {
              setChoice(item.host);
              setBase(item.base);
              setPeak(item.peak);
              setExtras(item.extra);
              setBurst(146);
            }}
          >
            {item.name} · {item.peak}
          </button>
        ))}
      </div>
      <div className={s.calc}>
        <div className={s.controls}>
          <label>
            {ja ? "インスタンスタイプ" : "Instance type"}
            <select value={choice} onChange={(e) => setChoice(Number(e.target.value))}>
              {hosts.map((h, i) => (
                <option key={h.type} value={i}>
                  {h.type} · {h.cpu} vCPU · {h.ram} GiB
                </option>
              ))}
            </select>
          </label>
          {slider(
            ja ? "通常の同時実行数" : "Baseline concurrency",
            base,
            (n) => {
              setBase(n);
              setPeak(Math.max(n, peak));
            },
            1,
            42,
          )}
          {slider(ja ? "ピークの同時実行数" : "Peak concurrency", peak, setPeak, base, 42, base === 42)}
          {slider(
            ja ? "月間のピーク時間" : "Hours at peak per month",
            burst,
            setBurst,
            1,
            hours,
            min === max,
          )}
          <label>
            {ja ? "月間の追加費用（米ドル）" : "Additional monthly costs (USD)"}
            <input
              type="number"
              min="0"
              max="1000000"
              step="0.01"
              value={extras}
              aria-invalid={!validPrice(extras)}
              onChange={(e) => setExtras(e.target.value)}
            />
          </label>
          <small>
            {!validPrice(extras)
              ? ja
                ? "0から1,000,000までの金額を入力してください。"
                : "Enter a number from 0 to 1,000,000."
              : ja
                ? "初期値は制御用サービスの仮定額です。実際のネットワーク、運用、サポートなどの費用に置き換えてください。"
                : "The $17 or $29 allowance models the fleet service. Replace it with your full overhead, including networking, operations and support."}
          </small>
          <details className={s.rates}>
            <summary>
              {ja ? "単価を変更（米ドル）" : "Edit unit prices (USD)"}
              {!ratesValid && (ja ? " — 要確認" : " — check prices")}
            </summary>
            {fields.map(([key, title, fallback]) => (
              <label key={key}>
                {title}
                <input
                  type="number"
                  min="0"
                  max="1000000"
                  step="any"
                  value={prices[key] ?? String(fallback)}
                  aria-invalid={!validPrice(prices[key] ?? String(fallback))}
                  onChange={(e) => setPrices({ ...prices, [key]: e.target.value })}
                />
              </label>
            ))}
            {!ratesValid && (
              <small role="alert">
                {ja ? "0から1,000,000までの金額を入力してください。" : "Enter a price from 0 to 1,000,000."}
              </small>
            )}
            <button type="button" className="mt-3" onClick={() => setPrices({})}>
              {ja ? "すべての単価を初期値に戻す" : "Reset all unit prices"}
            </button>
          </details>
        </div>
        <div className={s.bill} aria-live="polite" aria-atomic="true">
          <div className={s.eyebrow}>{ja ? "月額の概算" : "Estimated monthly cost"}</div>
          <strong>{valid ? usd.format(total) : "—"}</strong>
          <p>
            {ja
              ? `通常${min}台、ピーク時${max}台。1台あたり最大${host.slots}環境。`
              : `${min} always on · ${max} at peak · ${host.slots} slots per host`}
          </p>
          <div className={s.bar} aria-hidden="true">
            {items.map(([label, value]) => (
              <i key={label} style={{ width: valid && total > 0 ? `${(100 * value) / total}%` : "0%" }} />
            ))}
          </div>
          {items.map(([label, value]) => (
            <div className={s.line} key={label}>
              <span>{label}</span>
              <b>{!valid ? "—" : usd.format(value)}</b>
            </div>
          ))}
          <small>
            {ja
              ? `ピーク時に1台停止した場合の残り容量は${(max - 1) * host.slots}環境です。状態の復元には別の対策が必要です。`
              : `If one host fails at peak, ${(max - 1) * host.slots} slots remain. Recovering a lost guest’s state requires a separate recovery plan.`}
          </small>
          <small>
            {ja
              ? `1台あたり30 GiBのルートディスクと${host.data} GiBのデータディスクを使用します。実際の単価はリージョンによって異なります。`
              : `Each host includes a 30 GiB root disk and a ${host.data} GiB data disk. Prices are illustrative. Enter your region’s rates for a closer estimate.`}
          </small>
          <div className={s.links}>
            <a href={draft("Kumoba Enterprise — AWS " + host.type, summary)}>
              {ja ? "この構成でメールを作成" : "Draft an email with this configuration"} ↗
            </a>
          </div>
        </div>
      </div>
    </>
  );
}
