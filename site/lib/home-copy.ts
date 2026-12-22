import type { SceneName } from "@/components/home/scenes/registry";
import type { Lang } from "./i18n";

type Section = { scene: SceneName; title: string; body: string; alt: string };

export type HomeCopy = {
  title: string;
  description: string;
  badge: string;
  verificationBadge: string;
  verificationCta: string;
  architectureLink: string;
  heading: string;
  tagline: string;
  primary: { text: string; url: string };
  secondary: { text: string; url: string };
  star: string;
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
    description: "Fast sandboxes for AI agents. Each sandbox is a real VM running on Kumoba's built-in, Verus-verified Rust VMM that boots in under a second, on your laptop, your servers or your cloud.",
    badge: "alpha",
    verificationBadge: "828 Verus proofs",
    verificationCta: "Explore formal verification",
    architectureLink: "See how the built-in VMM works",
    heading: "Fast sandboxes for AI agents",
    tagline: "Real VMs powered by a built-in, Verus-verified Rust VMM that boot in under a second—on your laptop, your servers or your cloud. Includes a desktop your agent can see and use.",
    primary: { text: "Get started", url: "/getting-started" },
    secondary: { text: "Use from your agent", url: "/guide/coding-agents" },
    star: "Star on GitHub",
    demoTitle: "Give your agent a computer",
    demoBody: "A real run on an Apple silicon Mac: Claude Code uses a sandbox desktop with kumoba's CLI, reading the screen's UI tree and clicking, in a VM that can reach only kumoba.dev. Only the prompt typing is sped up.",
    demoLabel: "Claude Code in a terminal uses a kumoba sandbox desktop with kumoba commands: it opens Chromium, goes to kumoba.dev, finds the live view guide in the docs and answers with the command that opens the live view, while the live view window shows every click.",
    heroAlt: "A field of small cubes where one cube at a time rises and lights up, like a sandbox booting, then settles",
    sections: [
      {
        scene: "desktop",
        title: "A desktop your agent can use",
        body: "Any coding agent with a shell can take a screenshot, list the buttons on screen, click and type, each with one kumoba command. You watch every step live in your browser.",
        alt: "A sandbox desktop with moving windows and a cursor, mirrored onto a smaller plate labelled your browser",
      },
      {
        scene: "fanout",
        title: "Built for agents",
        body: "The agent skill teaches Claude Code, Codex and Cursor the CLI. Every command has a JSON Schema and returns the guest's exit code, and a failed one prints the next command to run.",
        alt: "An agent node sending pulses along curves to a grid of tiles that light up as each pulse lands",
      },
      {
        scene: "strata",
        title: "Real VMs, verified in Verus",
        body: "Each sandbox runs on Kumoba's built-in Rust VMM with its own kernel—not a shared one—with memory layout, virtio DMA and snapshot safety proved in Verus.",
        alt: "Three stacked plates labelled kernel, guest and desktop that slowly separate and close",
      },
      {
        scene: "timeline",
        title: "Fast",
        body: "A sandbox boots and runs its first command in about half a second on an Apple silicon Mac.",
        alt: "Three blocks labelled create, boot and first command filling in one after another",
      },
      {
        scene: "boundary",
        title: "Proved boundaries, safe by default",
        body: "Egress allowlists, secrets that never enter the VM, confined host folders and a log of every connection—backed by 828 Verus proofs checked in CI.",
        alt: "A sandbox inside a dashed boundary, with dots that stop at the edge except at a few allowed gaps",
      },
      {
        scene: "anywhere",
        title: "Runs anywhere",
        body: "Your laptop, your servers, your cloud, with no account. On an Apple silicon Mac a sandbox can run macOS too. Apache-2.0.",
        alt: "A laptop, a server and a cloud stack on one base plate, each lighting up in turn",
      },
    ],
    sceneLabels: { fastTime: "about half a second", fastWhere: "on an Apple silicon Mac" },
    codeTitle: "Use it from code",
    codeBody: "Install the SDK with `npm install kumoba`. `new Kumoba()` finds the daemon by itself, and `run` returns the guest's exit code, stdout and stderr.",
    codeLinks: [
      { text: "TypeScript SDK", url: "/typescript" },
      { text: "Rust", url: "/rust" },
      { text: "HTTP API", url: "/http-api" },
      { text: "Formal verification", url: "/verification" },
    ],
    quickstartTitle: "Quick start",
    macos: "On macOS install zstd first:",
    guide: { before: "The ", link: "getting started guide", after: " walks through the rest.", url: "/getting-started" },
    footer: "Alpha software: APIs, file formats and images may change between releases. Apache-2.0.",
  },
  ja: {
    title: "kumoba | AIエージェントのための高速サンドボックス",
    description: "AIエージェントのための高速サンドボックスです。Verusで形式検証された内蔵Rust VMMにより1秒未満で起動する本物のVMを、ノートPCでも、サーバーでも、クラウドでも動かせます。",
    badge: "アルファ版",
    verificationBadge: "Verus 828件の形式証明",
    verificationCta: "形式検証の証明内容を見る",
    architectureLink: "内蔵VMMの仕組みを見る",
    heading: "AIエージェントのための高速サンドボックス",
    tagline: "Verusで形式検証された内蔵Rust VMMにより、1秒未満で起動する本物のVMです。ノートPCでも、サーバーでも、クラウドでも動き、エージェントが操作できるデスクトップを備えています。",
    primary: { text: "はじめに", url: "/ja/getting-started" },
    secondary: { text: "エージェントから使う", url: "/ja/guide/coding-agents" },
    star: "GitHubでスター",
    demoTitle: "エージェントにコンピューターを渡す",
    demoBody: "Apple silicon Macで実際に動かした様子です。Claude CodeがkumobaのCLIでサンドボックスのデスクトップを使い、画面のUIツリーを読みながらクリックして操作します。VMから接続できるのはkumoba.devだけです。早送りしているのはプロンプトの入力だけです。",
    demoLabel: "ターミナルのClaude Codeがkumobaのコマンドでサンドボックスのデスクトップを使う様子。Chromiumを開いてkumoba.devに移動し、ドキュメントからライブビューのガイドを見つけて、ライブビューを開くコマンドを答えます。その間のクリックはすべてライブビューのウィンドウに映ります。",
    heroAlt: "小さな立方体が並び、サンドボックスの起動のように1つずつ持ち上がって光り、元に戻る図",
    sections: [
      {
        scene: "desktop",
        title: "エージェントが使えるデスクトップ",
        body: "シェルを使えるコーディングエージェントなら、スクリーンショットの取得、画面上のボタンの一覧、クリック、入力を、それぞれkumobaのコマンド1つで行えます。その一つひとつをブラウザのライブビューで見守れます。",
        alt: "2つのウィンドウと動くカーソルがあるデスクトップと、同じ画面を映す小さなブラウザの図",
      },
      {
        scene: "fanout",
        title: "エージェント向け",
        body: "エージェントスキルが、Claude Code、Codex、CursorにCLIの使い方を教えます。すべてのコマンドにJSON Schemaがあり、ゲストの終了コードを返し、失敗したときは次に実行するコマンドを表示します。",
        alt: "エージェントから曲線に沿ってパルスが送られ、届いたタイルが光る図",
      },
      {
        scene: "strata",
        title: "Verusで検証された本物のVM",
        body: "サンドボックスは独自カーネルを持つハードウェア分離VMです。内蔵Rust VMMのメモリ配置・DMA境界・スナップショットをVerusで形式検証しています。",
        alt: "kernel、guest、desktopと書かれた3枚の板がゆっくり離れては重なる図",
      },
      {
        scene: "timeline",
        title: "高速",
        body: "サンドボックスは、Apple silicon Macで約0.5秒で起動し、最初のコマンドを実行します。",
        alt: "create、boot、first commandと書かれた3つの区間が順に満ちていく図",
      },
      {
        scene: "boundary",
        title: "証明された境界、安全なデフォルト",
        body: "通信先の許可リスト、VMに入らないシークレット、ホストフォルダー隔離、全接続ログ。828個のVerus証明を毎回のCIで検証しています。",
        alt: "点線の境界の中にサンドボックスがあり、点は許可されたすき間以外では境界で止まる図",
      },
      {
        scene: "anywhere",
        title: "どこでも動く",
        body: "ノートPCでも、サーバーでも、クラウドでも動き、アカウントは不要です。Apple silicon MacならmacOSのサンドボックスも使えます。Apache-2.0です。",
        alt: "ノートPC、サーバー、クラウドが1枚の台の上に並び、順に光る図",
      },
    ],
    sceneLabels: { fastTime: "約0.5秒", fastWhere: "Apple silicon Macの場合" },
    codeTitle: "コードから使う",
    codeBody: "`npm install kumoba`でSDKをインストールします。`new Kumoba()`はデーモンを自動で見つけ、`run`はゲストの終了コード、標準出力、標準エラー出力を返します。",
    codeLinks: [
      { text: "TypeScript SDK(英語)", url: "/typescript" },
      { text: "Rust(英語)", url: "/rust" },
      { text: "HTTP API(英語)", url: "/http-api" },
      { text: "形式検証", url: "/ja/verification" },
    ],
    quickstartTitle: "クイックスタート",
    macos: "macOSでは先にzstdをインストールしてください:",
    guide: { before: "続きは", link: "はじめに", after: "で説明しています。", url: "/ja/getting-started" },
    footer: "アルファ版です。API、ファイル形式、イメージはリリース間で変わる可能性があります。Apache-2.0。",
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
