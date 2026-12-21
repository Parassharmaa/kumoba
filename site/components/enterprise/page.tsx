import Link from "next/link";
import type { Metadata } from "next";
import { i18n, type Lang, localePath } from "@/lib/i18n";
import { alternates, socialMetadata } from "@/lib/metadata";
import { repoUrl } from "@/lib/repo";
import { Architecture } from "./architecture";
import { Contact } from "./contact";
import { Calculator } from "./calculator";
import s from "./enterprise.module.css";

const routes = ["/enterprise", "/enterprise/aws"] as const;
export function enterpriseMetadata(lang: Lang, aws = false): Metadata {
  const ja = lang === "ja";
  const path = routes[aws ? 1 : 0];
  const title = aws
    ? ja
      ? "AWSでのサンドボックス費用の試算"
      : "AWS sandbox cost calculator"
    : ja
      ? "自社環境向けの導入支援と長期サポート"
      : "Enterprise deployment and long-term support";
  const description = aws
    ? ja
      ? "東京リージョンでkumobaを運用する場合のEC2とストレージの月額を試算します。"
      : "Estimate monthly EC2 and storage costs for a self-hosted Kumoba fleet in Tokyo."
    : ja
      ? "自社のクラウドやオンプレミスでAIエージェント用VMを運用。導入支援、更新、長期サポートをご相談ください。"
      : "Deploy VM sandboxes for AI agents on your own infrastructure. Get help with a pilot, upgrades and long-term maintenance.";
  return {
    title,
    description,
    alternates: { canonical: localePath(lang, path), ...alternates(path, i18n.languages) },
    ...socialMetadata(lang, title, description, path),
  };
}

const offers = [
  [
    "Self-host",
    "Free",
    "Use the Apache-2.0 runtime on your hardware. No Kumoba account or per-sandbox license fee. You cover infrastructure and operations.",
  ],
  [
    "Deployment pilot",
    "Fixed scope",
    "Bring one workload and a test environment. Together we measure capacity, test network restrictions and rehearse an upgrade. Take home the configuration, cost estimate and runbook.",
  ],
  [
    "Ongoing support",
    "By agreement",
    "Get private troubleshooting, configuration reviews and help planning upgrades. Agree on contact hours and response targets before rollout.",
  ],
  [
    "Long-term support",
    "LTS",
    "Keep an agreed release line for a defined term. Get security triage, agreed backports or mitigations, and a migration plan. Specify the versions and platforms you need.",
  ],
];
const offersJa = [
  [
    "セルフホスト",
    "無料",
    "Apache-2.0のランタイムを自社で運用できます。アカウント登録や環境ごとのライセンス料は不要です。インフラ費用と運用はお客様の負担です。",
  ],
  [
    "導入パイロット",
    "個別見積もり",
    "お客様の検証環境で1つの業務を実行し、容量と通信制限を確認して更新をリハーサルします。構成、費用の試算、運用手順書をお渡しします。",
  ],
  [
    "運用サポート",
    "個別契約",
    "非公開での障害調査、設定のレビュー、更新計画を支援します。受付時間と初回応答の目標は事前に合意します。",
  ],
  [
    "長期サポート",
    "LTS",
    "契約期間中は対象バージョンの脆弱性を評価し、合意した修正のバックポートや緩和策、移行計画を提供します。必要なバージョンと環境をお知らせください。",
  ],
];

export function EnterprisePage({ lang }: { lang: Lang }) {
  const ja = lang === "ja";
  const url = (path: string) => localePath(lang, path);
  return (
    <main className={s.page}>
      <section className={s.hero}>
        <div>
          <p className={s.eyebrow}>{ja ? "法人向けサポート" : "Enterprise support"}</p>
          <h1>
            {ja
              ? "自社環境で動かす、AIエージェントのためのVM。"
              : "Run agent sandboxes on your infrastructure."}
          </h1>
          <p className={s.lead}>
            {ja
              ? "AWSやオンプレミスでコードの実行やブラウザテストを行えます。ネットワークとデータはお客様が管理し、kumobaの開発者が導入や更新を支援します。"
              : "Give coding and browser agents an isolated VM in your AWS account or on your own servers. You control the network and storage. Kumoba maintainers help you deploy and upgrade."}
          </p>
          <div className={s.links}>
            <a className={s.primary} href="#contact">
              {ja ? "導入について相談" : "Discuss a pilot"} ↓
            </a>
            <Link href={url(routes[1])}>{ja ? "AWS費用を試算" : "Estimate AWS costs"} →</Link>
          </div>
        </div>
        <Architecture lang={lang} />
      </section>
      <section className={s.split}>
        <div>
          <p className={s.eyebrow}>{ja ? "導入と保守" : "Deployment & maintenance"}</p>
          <h2>{ja ? "必要な支援を選ぶ" : "Choose how much help you need"}</h2>
          <p>
            {ja
              ? "有償支援は個別見積もりです。ホスト、監視、日々の運用はお客様が担当します。"
              : "Paid services are quoted by scope. Your team operates the hosts, monitors the fleet and owns incident response."}
          </p>
          <Link href={url("/guide/fleet")}>{ja ? "フリートの構成を見る" : "Read the fleet guide"} →</Link>
        </div>
        <div>
          {(ja ? offersJa : offers).map(([title, tag, detail]) => (
            <div className={s.offer} key={title}>
              <h3>
                {title}
                <span>{tag}</span>
              </h3>
              <p>{detail}</p>
            </div>
          ))}
          <p>
            {ja
              ? "kumobaはアルファ版です。一般向けのセキュリティ修正は最新版が対象です。過去版の保守には対象バージョン、期間、範囲を明記した契約が必要です。"
              : "Kumoba is in alpha. Public security fixes cover the latest release. Maintenance of older versions requires a written LTS agreement naming the release, scope and dates."}
          </p>
          <div className={s.links}>
            <a href="/security#supported-versions">{ja ? "保守ポリシー（英語）" : "Support policy"} →</a>
            <Link href={url("/guide/upgrade")}>{ja ? "更新手順" : "Upgrade guide"} →</Link>
          </div>
        </div>
      </section>
      <section className={s.split} id="contact">
        <div>
          <p className={s.eyebrow}>{ja ? "お問い合わせ" : "Contact the maintainers"}</p>
          <h2>{ja ? "どんな環境で使いますか？" : "Tell us about your workload"}</h2>
          <p>
            {ja
              ? "導入先や規模が未定でもご相談ください。見積もりには、対象バージョンや導入時期が役立ちます。"
              : "Ask about a pilot, a support quote or an LTS release. Include your preferred timeline and any version you need to keep."}
          </p>
          <aside>
            <h3>{ja ? "コミュニティ" : "Community"}</h3>
            <a href={repoUrl + "/issues/new?template=feature-request.yml"}>
              {ja ? "機能を提案" : "Request a feature"} ↗
            </a>
            <a href={repoUrl + "/blob/main/CONTRIBUTING.md"}>
              {ja ? "コードで貢献" : "Contribute a change"} ↗
            </a>
            <a href={repoUrl + "/security/advisories/new"}>
              {ja ? "脆弱性を非公開で報告" : "Report a vulnerability privately"} ↗
            </a>
          </aside>
        </div>
        <Contact lang={lang} />
      </section>
    </main>
  );
}

export function AwsPage({ lang }: { lang: Lang }) {
  const ja = lang === "ja";
  const back = localePath(lang, routes[0]);
  return (
    <main className={s.page}>
      <div className={s.intro}>
        <Link href={back}>← {ja ? "法人向けサポート" : "Enterprise support"}</Link>
        <h1>{ja ? "AWSでの月額を試算" : "Estimate your AWS bill"}</h1>
        <p className={s.lead}>
          {ja
            ? "東京リージョンのLinuxオンデマンド料金で、1環境あたり2 vCPU、8 GiBのサンドボックスを想定します。"
            : "Model an x86_64 Linux fleet in Tokyo with 2 vCPUs and 8 GiB of RAM per sandbox. Set your usual load and how often you need extra hosts."}
        </p>
      </div>
      <Calculator lang={lang} />
      <section className={s.split}>
        <div>
          <p className={s.eyebrow}>ap-northeast-1 · USD</p>
          <h2>{ja ? "構成と前提条件" : "What the estimate covers"}</h2>
          <Link className={s.primary} href={back + "#contact"}>
            {ja ? "構成を相談" : "Review my workload"} →
          </Link>
        </div>
        <div>
          <h3>{ja ? "構成例" : "Example deployment"}</h3>
          <p>
            {ja
              ? "自社VPC内でアプリからフリートAPIに接続します。プライベートサブネットのEC2でネストされた仮想化を有効にし、KVMを確認します。プレビューはAPIと分離し、必要な外部通信のみ許可します。"
              : "Your app calls the fleet API inside your VPC. Enable nested virtualization and verify KVM on EC2 hosts in private subnets. Route signed previews separately and allow only required outbound destinations."}
          </p>
          <p>
            {ja
              ? "この例では必要なホストを追加し、ドレインしてから縮退します。自動スケーリングと障害復旧は別途構築してください。"
              : "This example assumes you provision extra hosts and drain them before scale-in. Build and test your own scaling and recovery automation. Hibernating a VM frees a slot, but EC2 keeps billing until you stop or remove the host."}
          </p>
          <h3>{ja ? "計算方法" : "Sizing and assumptions"}</h3>
          <p>
            {ja
              ? "月730時間。基本台数とピーク時の追加台数はそれぞれ切り上げ、追加分のディスクも時間按分します。gp3のデータ用ボリュームは250 MiB/秒です。R8iはCPUを最大1.75倍割り当てます。CPU負荷が高い場合はM8iで検証してください。"
              : "We round host counts up for each load level and prorate compute and disks over 730 hours. Data volumes use 250 MiB/s of gp3 throughput. R8i plans allocate up to 1.75 guest vCPUs per host vCPU. Try M8i for CPU-heavy jobs."}
          </p>
          <p>
            {ja
              ? "既存のネットワークを想定した概算です。追加費用に含めない限り、NAT、転送、ログ、バックアップ、保管中のディスク、税金、運用、サポート費は含みません。割引は適用していません。"
              : "This planning estimate assumes an existing network. Add NAT, data transfer, logging, backups, retained volumes, taxes, operator time and support separately. No discounts or spare failover hosts are included."}
          </p>
          <small>
            {ja ? "料金参照日" : "On-Demand rates"} · 2026-12-19 ·{" "}
            <a href="https://pricing.us-east-1.amazonaws.com/offers/v1.0/aws/AmazonEC2/current/ap-northeast-1/index.csv">
              EC2 (CSV)
            </a>{" "}
            · <a href="https://aws.amazon.com/ebs/pricing/">EBS</a> ·{" "}
            <a href="https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/amazon-ec2-nested-virtualization.html">
              KVM
            </a>
          </small>
        </div>
      </section>
    </main>
  );
}
