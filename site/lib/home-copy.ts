import type { SceneName } from "@/components/home/scenes/registry";
import type { Lang } from "./i18n";

type Section = { scene: SceneName; title: string; body: string; alt: string };

export type HomeCopy = {
  title: string;
  description: string;
  verificationLink: string;
  architectureLink: string;
  heading: string;
  tagline: string;
  primary: { text: string; url: string };
  secondary: { text: string; url: string };
  heroAlt: string;
  demoTitle: string;
  demoBody: string;
  demoLabel: string;
  sections: Section[];
  sceneLabels: Record<string, string>;
  codeTitle: string;
  codeBody: string;
  codeLinks: { text: string; url: string }[];
  quickstartTitle: string;
  macos: string;
  guide: { before: string; link: string; after: string; url: string };
  footer: string;
};

export const homeCopy: Record<Lang, HomeCopy> = {
  en: {
    title: "kumoba | Fast sandboxes for AI agents",
    description: "Fast VM sandboxes for AI agents. Boot isolated Linux or macOS VMs in under a second on your laptop, servers, or cloud, with a built-in desktop your agent can drive.",
    verificationLink: "See what is formally verified",
    architectureLink: "How kumoba works",
    heading: "Fast sandboxes for AI agents",
    tagline: "Real VMs that boot in under a second on your laptop, servers, or cloud, with a built-in Linux desktop your agent can see and drive.",
    primary: { text: "Get started", url: "/getting-started" },
    secondary: { text: "Use from your agent", url: "/guide/coding-agents" },
    heroAlt: "A field of small cubes where one cube at a time rises and lights up, like a sandbox booting, then settles",
    demoTitle: "Give your agent a computer",
    demoBody: "Claude Code driving a sandbox desktop through the kumoba CLI on an Apple silicon Mac. The VM can reach only kumoba.dev, while every click streams live to the browser.",
    demoLabel: "Claude Code in a terminal uses a kumoba sandbox desktop with kumoba commands: it opens Chromium, goes to kumoba.dev, finds the live view guide in the docs and answers with the command that opens the live view, while the live view window shows every click.",
    sections: [
      {
        scene: "desktop",
        title: "A desktop your agent can drive",
        body: "Any coding agent with a shell can take screenshots, read the UI tree, click, and type through plain kumoba commands while you watch live in your browser.",
        alt: "A sandbox desktop with moving windows and a cursor, mirrored onto a smaller plate labelled your browser",
      },
      {
        scene: "fanout",
        title: "Built for coding agents",
        body: "Install the agent skill or connect over MCP so Claude Code, Codex, and Cursor can run sandboxes directly. Every command has a JSON Schema, returns the guest exit code, and prints a next-step hint on errors.",
        alt: "An agent node sending pulses along curves to a grid of tiles that light up as each pulse lands",
      },
      {
        scene: "strata",
        title: "Isolated VMs with their own kernel",
        body: "Each sandbox runs inside kumoba's built-in Rust VMM with its own Linux kernel, disk, and egress proxy, keeping untrusted agent code separated from your host.",
        alt: "Three stacked plates labelled kernel, guest and desktop that slowly separate and close",
      },
      {
        scene: "timeline",
        title: "Sub-second startup",
        body: "A fresh sandbox boots and runs its first command in about half a second on an Apple silicon Mac.",
        alt: "Three blocks labelled create, boot and first command filling in one after another",
      },
      {
        scene: "boundary",
        title: "Strict network and secret boundaries",
        body: "Restrict outbound traffic with per-sandbox allowlists, keep API keys out of guest memory, confine host folders, and inspect every connection in the access log. Core isolation boundaries are formally verified in Verus on every commit.",
        alt: "A sandbox inside a dashed boundary, with dots that stop at the edge except at a few allowed gaps",
      },
      {
        scene: "anywhere",
        title: "Runs on your hardware",
        body: "Start on your laptop and scale to your own Linux servers or cloud with no account required. Apple silicon Macs can also run macOS sandboxes. Apache-2.0.",
        alt: "A laptop, a server and a cloud stack on one base plate, each lighting up in turn",
      },
    ],
    sceneLabels: { fastTime: "about half a second", fastWhere: "on an Apple silicon Mac" },
    codeTitle: "Use it from code",
    codeBody: "Install the SDK with `npm install kumoba`. `new Kumoba()` connects to your local daemon automatically, and `run` returns the exit code, stdout, and stderr.",
    codeLinks: [
      { text: "TypeScript SDK", url: "/typescript" },
      { text: "Rust", url: "/rust" },
      { text: "HTTP API", url: "/http-api" },
      { text: "Formal verification", url: "/verification" },
    ],
    quickstartTitle: "Quick start",
    macos: "On macOS, install zstd first:",
    guide: { before: "See the ", link: "getting started guide", after: " for full setup and desktop steps.", url: "/getting-started" },
    footer: "Alpha software (APIs and image formats may change between 0.x releases) · Apache-2.0",
  },
  ja: {
    title: "kumoba | AIエージェントのための高速サンドボックス",
    description: "AIエージェントのための高速なVMサンドボックス。ノートPC、サーバー、クラウドで1秒未満で起動するLinuxおよびmacOSのVMを動かせ、エージェントが操作できるデスクトップも備えています。",
    verificationLink: "形式検証の範囲を見る",
    architectureLink: "kumobaの仕組みを見る",
    heading: "AIエージェントのための高速サンドボックス",
    tagline: "ノートPC、サーバー、クラウドで1秒未満で起動する独立したVMです。エージェントが見て操作できるLinuxデスクトップも備えています。",
    primary: { text: "はじめに", url: "/ja/getting-started" },
    secondary: { text: "エージェントから使う", url: "/ja/guide/coding-agents" },
    heroAlt: "小さな立方体が並び、サンドボックスの起動のように1つずつ持ち上がって光り、元に戻る図",
    demoTitle: "エージェントにコンピューターを渡す",
    demoBody: "Apple silicon Mac上でClaude Codeがkumoba CLIからデスクトップを操作している実例です。VMの通信先はkumoba.devのみに制限され、すべての操作をブラウザでリアルタイムに確認できます。",
    demoLabel: "ターミナルのClaude Codeがkumobaのコマンドでサンドボックスのデスクトップを使う様子。Chromiumを開いてkumoba.devに移動し、ドキュメントからライブビューのガイドを見つけて、ライブビューを開くコマンドを答えます。その間のクリックはすべてライブビューのウィンドウに映ります。",
    sections: [
      {
        scene: "desktop",
        title: "エージェントが操作できるデスクトップ",
        body: "シェルを使えるコーディングエージェントなら、スクリーンショット取得、UIツリー読み取り、クリック、入力をkumobaのコマンドだけで実行できます。ブラウザのライブビューからリアルタイムで見守れます。",
        alt: "2つのウィンドウと動くカーソルがあるデスクトップと、同じ画面を映す小さなブラウザの図",
      },
      {
        scene: "fanout",
        title: "コーディングエージェント向け設計",
        body: "エージェントスキルやMCPを通じてClaude Code、Codex、Cursorからそのまま使えます。すべてのコマンドはJSON Schemaを持ち、ゲストの終了コードを返し、エラー時は次の操作ヒントを表示します。",
        alt: "エージェントから曲線に沿ってパルスが送られ、届いたタイルが光る図",
      },
      {
        scene: "strata",
        title: "独自カーネルを持つ分離VM",
        body: "各サンドボックスはkumoba内蔵のRust製VMM上で独自のLinuxカーネル、ディスク、通信プロキシとともに動き、エージェントのコードをホストから確実に分離します。",
        alt: "kernel、guest、desktopと書かれた3枚の板がゆっくり離れては重なる図",
      },
      {
        scene: "timeline",
        title: "1秒未満で起動",
        body: "Apple silicon Macでは、新しいサンドボックスの起動から最初のコマンド実行まで約0.5秒で完了します。",
        alt: "create、boot、first commandと書かれた3つの区間が順に満ちていく図",
      },
      {
        scene: "boundary",
        title: "厳格な通信制御とシークレット保護",
        body: "サンドボックスごとの許可リスト、VMに入らないAPIキー、隔離されたホストフォルダー、全接続ログを備えています。主要な安全境界はコミットごとにVerusで形式検証しています。",
        alt: "点線の境界の中にサンドボックスがあり、点は許可されたすき間以外では境界で止まる図",
      },
      {
        scene: "anywhere",
        title: "自分の環境でどこでも動く",
        body: "アカウント登録なしでノートPCから自社サーバー、クラウドまでそのまま動かせます。Apple silicon MacではmacOSサンドボックスにも対応しています。Apache-2.0。",
        alt: "ノートPC、サーバー、クラウドが1枚の台の上に並び、順に光る図",
      },
    ],
    sceneLabels: { fastTime: "約0.5秒", fastWhere: "Apple silicon Macの場合" },
    codeTitle: "コードから使う",
    codeBody: "`npm install kumoba`でSDKをインストールします。`new Kumoba()`はローカルのデーモンに自動接続し、`run`は終了コード、標準出力、標準エラー出力を返します。",
    codeLinks: [
      { text: "TypeScript SDK(英語)", url: "/typescript" },
      { text: "Rust(英語)", url: "/rust" },
      { text: "HTTP API(英語)", url: "/http-api" },
      { text: "形式検証", url: "/ja/verification" },
    ],
    quickstartTitle: "クイックスタート",
    macos: "macOSでは先にzstdをインストールしてください:",
    guide: { before: "詳しい手順は", link: "はじめに", after: "を参照してください。", url: "/ja/getting-started" },
    footer: "アルファ版（0.x間ではAPIやイメージ形式が変わる場合があります） · Apache-2.0",
  },
};

export const installCommand = "curl -fsSL https://kumoba.dev/install.sh | bash";

export const quickstart = `curl -fsSL https://kumoba.dev/install.sh | bash
export PATH="$HOME/.kumoba/bin:$PATH"
kumobad &
kumoba run -- python3 -c 'print(21 * 2)'`;

export const macosInstall = "brew install zstd";

export const sdkSample = `import { Kumoba } from "kumoba";

const kumoba = new Kumoba();

const once = await kumoba.run("python3 --version");
console.log(once.stdout);

const sandbox = await kumoba.create({ user: "kumoba" });
await sandbox.files.write("/workspace/a.txt", "hello");
console.log((await sandbox.run("cat /workspace/a.txt")).stdout);
await sandbox.delete();`;
