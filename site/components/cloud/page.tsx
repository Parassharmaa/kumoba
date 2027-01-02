import type { Metadata } from "next";
import Link from "next/link";
import { Code } from "@/components/home/code";
import { SceneFigure } from "@/components/home/scene";
import { SceneMotion } from "@/components/home/scene-motion";
import { landing } from "@/components/site/landing";
import { i18n, type Lang, localePath } from "@/lib/i18n";
import { alternates, socialMetadata } from "@/lib/metadata";
import { WaitlistForm } from "./form";
import s from "./cloud.module.css";

const PATH = "/cloud";

const connectSample = `export KUMOBA_URL=https://api.kumoba.dev
export KUMOBA_TOKEN=km_live_...
kumoba run -- python3 --version`;

export function cloudMetadata(lang: Lang): Metadata {
  const ja = lang === "ja";
  const title = ja ? "Kumoba Cloud（早期アクセス）" : "Kumoba Cloud — Early access";
  const description = ja
    ? "ホスト構築なしでkumobaの分離VMサンドボックスとライブデスクトップを利用できるKumoba Cloudの先行登録。"
    : "Join the waitlist for Kumoba Cloud: sub-second verified VM sandboxes with a built-in desktop, without managing KVM hosts.";
  return {
    title,
    description,
    alternates: { canonical: localePath(lang, PATH), ...alternates(PATH, i18n.languages) },
    ...socialMetadata(lang, title, description, PATH),
  };
}

const pillars = {
  en: [
    [
      "Same CLI, SDK, and MCP",
      "Point KUMOBA_URL and KUMOBA_TOKEN at Kumoba Cloud. Develop locally on your laptop, deploy to Kumoba Cloud, or self-host later with no code changes.",
    ],
    [
      "Desktop and browser built in",
      "Each sandbox is a real Linux VM with Chromium, UI-tree control, and a live browser view—no separate headless-browser service to wire up.",
    ],
    [
      "Verified boundaries",
      "Isolated kernels on kumoba-vmm, per-sandbox egress allowlists, host-held secrets that stay out of guest memory, and connection logs.",
    ],
  ],
  ja: [
    [
      "同じCLI・SDK・MCPをそのまま利用",
      "KUMOBA_URLとKUMOBA_TOKENを切り替えるだけ。手元のPCでの開発、Kumoba Cloud、自社環境へのセルフホストをコード変更なしで行き来できます。",
    ],
    [
      "デスクトップとブラウザを標準搭載",
      "各サンドボックスはChromium、UIツリー操作、ライブビューを備えた実VMです。別のブラウザ基盤を組み合わせる必要はありません。",
    ],
    [
      "形式検証された隔離とシークレット保護",
      "kumoba-vmmによる独立カーネル、サンドボックス単位の通信許可リスト、VMに入らないシークレット管理、接続ログを備えます。",
    ],
  ],
} satisfies Record<Lang, [string, string][]>;

export function CloudPage({ lang }: { lang: Lang }) {
  const ja = lang === "ja";
  const url = (path: string) => localePath(lang, path);

  return (
    <div className={`${landing.page} ${s.page}`}>
      <section className={landing.hero}>
        <div className="min-w-0">
          <p className={s.eyebrow}>{ja ? "Kumoba Cloud · 早期アクセス" : "Kumoba Cloud · Early access"}</p>
          <h1 className={landing.title}>
            {ja ? "ホスト管理なしで、kumobaをすぐ使う。" : "Run kumoba without managing hosts."}
          </h1>
          <p className={landing.lead}>
            {ja
              ? "同じVerus検証済みVMランタイム、ライブデスクトップ、CLIとSDKを、KVMサーバーの構築なしで使えるKumoba Cloudを準備しています。オープンソース版も引き続き自由にセルフホストできます。"
              : "We're building Kumoba Cloud around the same Verus-verified VM runtime, live desktop, CLI, and SDK—so you can spin up sandboxes without provisioning KVM hosts. The open-source runtime stays Apache-2.0."}
          </p>
          <div className={landing.actions}>
            <a className={landing.primary} href="#waitlist">
              {ja ? "ウェイトリストに登録" : "Join waitlist"}
            </a>
            <Link className={landing.secondary} href={url("/getting-started")}>
              {ja ? "ローカルで無料で試す" : "Self-host free"}
            </Link>
          </div>
        </div>
        <SceneFigure
          name="anywhere"
          label={
            ja
              ? "ノートPC、サーバー、クラウドで同じように動くkumoba"
              : "Laptop, server, and cloud sandboxes running the same kumoba runtime"
          }
          className="k-hero-figure"
          pad={36}
        />
      </section>

      <section className={s.pillars} aria-label={ja ? "特徴" : "Highlights"}>
        {pillars[lang].map(([title, body]) => (
          <div className={s.pillar} key={title}>
            <h3>{title}</h3>
            <p>{body}</p>
          </div>
        ))}
      </section>

      <section className={s.split} id="waitlist">
        <div className="min-w-0">
          <p className={s.eyebrow}>{ja ? "先行登録" : "Early access"}</p>
          <h2>{ja ? "ウェイトリストに登録" : "Join the waitlist"}</h2>
          <p>
            {ja
              ? "ご希望のリージョンと用途をもとに、早期アクセスの案内順と提供リージョンを決めています。数分で登録できます。"
              : "Tell us which region and workload you care about. We're prioritizing early access waves based on real demand."}
          </p>
          <div className={s.snippet}>
            <Code code={connectSample} lang="sh" title="CLI" />
          </div>
          <p>
            {ja
              ? "自社のAWSやオンプレミスに今すぐ導入したい場合は、法人向けサポートをご利用ください。"
              : "Need sandboxes inside your own AWS account or servers today? Self-hosting is free, with enterprise pilot and LTS support available."}
          </p>
          <div className={s.links}>
            <Link href={url("/enterprise")}>
              {ja ? "法人向けサポートを見る" : "Enterprise self-hosting"} →
            </Link>
            <Link href={url("/verification")}>
              {ja ? "形式検証 (Verus)" : "Formal verification"} →
            </Link>
          </div>
        </div>
        <WaitlistForm lang={lang} />
      </section>

      <SceneMotion />
    </div>
  );
}
