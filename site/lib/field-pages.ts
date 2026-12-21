import type { Lang } from "./i18n";
import { localePath } from "./i18n";

export type Local = readonly [en: string, ja: string];
export function translate(lang: Lang) {
  return (copy: Local) => copy[lang === "ja" ? 1 : 0];
}

export const alternatives = ["e2b", "daytona"] as const;
export const solutions = ["self-hosted-ai-sandbox", "private-ai-agents", "browser-automation"] as const;
export type Alternative = (typeof alternatives)[number];
export type Solution = (typeof solutions)[number];
export type Topic = Alternative | Solution;

export const pages = {
  e2b: {
    title: ["Kumoba vs E2B", "KumobaとE2Bの比較"],
    summary: [
      "Compare an operator-run fleet with E2B Cloud, BYOC and single-node Embed. See where the API, workloads and credentials live.",
      "自社運用のフリートとE2B Cloud、BYOC、単一ノードのEmbedを比較。API、実行環境、認証情報の置き場所を確認できます。",
    ],
    link: ["Who runs the API and the VMs?", "APIとVMの運用主体を比較"],
  },
  daytona: {
    title: ["Kumoba vs Daytona", "KumobaとDaytonaの比較"],
    summary: [
      "Both can run Linux agents in VMs. Compare Daytona v2 and Kumoba on host ownership, operating systems, session recovery and cost.",
      "どちらもVM上でLinuxエージェントを実行できます。Daytona v2とKumobaのホスト管理、OS、セッション復元、費用の違いを解説します。",
    ],
    link: ["Compare VM types, storage and billing", "VMの種類、ストレージ、課金を比較"],
  },
  "self-hosted-ai-sandbox": {
    title: ["Self-hosted AI sandboxes", "AIサンドボックスを自社で運用"],
    summary: [
      "Run agent code in a fresh VM on a laptop or server. Start with one host, measure the workload and decide when to add a fleet.",
      "手元のマシンやサーバーで、エージェントのコードを新しいVMに隔離します。1台で負荷を測り、フリートに移行する時期を判断します。",
    ],
    link: ["From one command to a fleet", "最初のコマンドからフリートまで"],
  },
  "private-ai-agents": {
    title: ["Private AI agents", "自社環境で動かすAIエージェント"],
    summary: [
      "Decide what agent code can reach. Keep credentials on the host, restrict outbound connections and check the access log.",
      "エージェントの接続先を制限し、認証情報をホストに保持します。アクセスログで通信を確認できます。",
    ],
    link: ["Test egress rules and protect credentials", "通信制御を検証し、認証情報を保護"],
  },
  "browser-automation": {
    title: ["Browser automation for QA", "QAのためのブラウザ自動化"],
    summary: [
      "Run Chromium in a disposable desktop VM. Test a form with real assertions, capture failure evidence and watch the same session live.",
      "使い捨てのデスクトップVMでChromiumを起動します。フォームの動作を検証し、失敗時の証跡を残して、同じセッションをライブで確認できます。",
    ],
    link: ["Try three browser test cases", "3つのテストケースを試す"],
  },
} as const satisfies Record<Topic, { title: Local; summary: Local; link: Local }>;

export function topicPath(topic: Topic, lang: Lang = "en") {
  return localePath(
    lang,
    (topic === "e2b" || topic === "daytona" ? "/alternatives/" : "/solutions/") + topic,
  );
}
