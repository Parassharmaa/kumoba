import type { Alternative, Local } from "@/lib/field-pages";

type Row = { topic: Local; kumoba: Local; other: Local; guide: string; sources: string[] };
type Comparison = {
  name: string;
  ours: Local;
  theirs: Local;
  note: Local;
  rows: Row[];
  experiment: Local;
  caution: Local;
};

const e2b = "https://docs.e2b.dev/";
const daytona = "https://www.daytona.com/docs/";
const runtime = [
  "Linux guests run on Kumoba's built-in, Verus-verified Rust VMM over Linux KVM or Apple silicon Hypervisor.framework. Each has its own kernel.",
  "LinuxゲストはLinux KVMまたはAppleシリコンのHypervisor.framework上でKumoba内蔵のVerus検証済みRust VMMを使い、それぞれ独自のカーネルで動きます。",
] as const;
const network = [
  "Set open, allowlist or blocked per sandbox. Change it while running and inspect connection decisions.",
  "環境ごとにopen、allowlist、blockedを設定。起動中も変更でき、通信の許可・拒否を確認できます。",
] as const;
const secrets = [
  "The host replaces placeholders in HTTPS requests to the destinations you specify.",
  "許可した宛先へのHTTPSリクエストで、ホストがプレースホルダーを実際の値に置き換えます。",
] as const;
const desktop = [
  "The default Linux image includes Chromium and a desktop. Use CDP selectors, UI trees or screen coordinates.",
  "標準LinuxイメージにはChromiumとデスクトップが含まれます。CDPのセレクター、UIツリー、画面座標で操作できます。",
] as const;
const cli = [
  "CLI, TypeScript SDK, Rust library, HTTP API and MCP. The Rust library can run without the daemon.",
  "CLI、TypeScript SDK、Rustライブラリ、HTTP API、MCP。Rustではデーモンを介さずに実行できます。",
] as const;
const hostCost = [
  "No per-sandbox license fee. Budget for host uptime, retained disks, networking and operating the fleet.",
  "環境ごとのライセンス料は不要。ホストの稼働時間、ディスクの保持、ネットワーク、運用の費用を見積もります。",
] as const;
const fleet = [
  "You run the API and workers. One fleet endpoint can place new sandboxes across multiple hosts.",
  "APIとワーカーを自社で運用。フリートの単一エンドポイントから複数ホストに新規環境を配置できます。",
] as const;

export const comparisons: Record<Alternative, Comparison> = {
  e2b: {
    name: "E2B",
    ours: [
      "You want to run the API and a fleet yourself, or develop on Apple silicon and deploy to Linux with the same CLI.",
      "APIと複数のホストを自社で運用したい場合や、Appleシリコンで開発し、同じCLIでLinuxに展開したい場合。",
    ],
    theirs: [
      "You want managed capacity, a Python SDK or an existing E2B integration. Consider Embed when you want the E2B stack on one machine.",
      "運用を任せたい場合や、Python SDKまたは既存のE2B連携を使う場合。1台で自社運用するならEmbedも候補です。",
    ],
    note: [
      "Embed is a separate self-hosted option. Cloud prices and BYOC operations do not describe an Embed installation.",
      "Embedは独立したセルフホスト構成です。Cloudの料金やBYOCの運用方法はEmbedには当てはまりません。",
    ],
    rows: [
      {
        topic: ["VM isolation", "VMの分離"],
        kumoba: runtime,
        other: [
          "E2B runs Linux sessions in Firecracker microVMs, each with its own kernel.",
          "Linuxセッションごとに、独自のカーネルを持つFirecracker microVMが起動します。",
        ],
        guide: "/architecture",
        sources: ["https://e2b.dev/enterprise"],
      },
      {
        topic: ["Operations", "運用主体"],
        kumoba: fleet,
        other: [
          "E2B operates Cloud and manages BYOC clusters in your cloud account. BYOC control traffic and aggregate usage metrics reach E2B.",
          "Cloudと、自社クラウド内のBYOCクラスターはE2Bが管理します。BYOCでは制御通信と集計した使用量がE2Bに届きます。",
        ],
        guide: "/guide/fleet",
        sources: ["https://e2b.dev/enterprise"],
      },
      {
        topic: ["Self-hosting", "セルフホスト"],
        kumoba: [
          "Start on a KVM host or an Apple silicon Mac. The fleet service is optional.",
          "KVMホストまたはAppleシリコン搭載Macで開始できます。フリートは任意です。",
        ],
        other: [
          "Embed puts the API and sandboxes on one x86_64 Linux KVM node. Its daily usage report can be disabled.",
          "Embedはx86_64 LinuxのKVMノード1台にAPIとゲストを配置します。日次の利用状況レポートは無効にできます。",
        ],
        guide: "/install",
        sources: [
          "https://github.com/e2b-dev/runtime/blob/main/embed/README.md",
          "https://e2b.dev/enterprise",
        ],
      },
      {
        topic: ["Idle sessions", "アイドル時"],
        kumoba: [
          "Pause retains a slot and RAM. Hibernate saves state to disk and frees both. Automatic hibernation requires x86_64 Linux.",
          "一時停止中は実行枠とメモリを保持します。休止で両方を解放します。自動休止はx86_64 Linux向けです。",
        ],
        other: [
          "Pause saves memory and files by default. Filesystem-only mode reboots the guest when it resumes.",
          "一時停止時にメモリとファイルを保存します。ファイルだけを保存するモードでは復元時に再起動します。",
        ],
        guide: "/guide/sandboxes",
        sources: [e2b + "sandbox/persistence"],
      },
      {
        topic: ["Forks", "フォーク"],
        kumoba: [
          "Fork a running Linux guest. A local child has its own disk but shares any supported writable host folders.",
          "起動中のLinuxゲストを複製します。ローカルの子は独立したディスクを持ちますが、マウントしたホストフォルダーは共有します。",
        ],
        other: [
          "Fork snapshots a running parent and starts independent copies. The capture can interrupt active streams to the parent.",
          "起動中の親を保存し、独立したコピーを起動します。保存時に親への接続が切れることがあります。",
        ],
        guide: "/guide/sandboxes",
        sources: [e2b + "sandbox/fork"],
      },
      {
        topic: ["Egress", "外部通信"],
        kumoba: network,
        other: [
          "Disable internet access or configure IP, CIDR and domain rules. Domain allowlisting requires a default deny rule.",
          "外部通信を無効化するか、IP、CIDR、ドメインのルールを指定します。ドメインの許可には既定の拒否ルールが必要です。",
        ],
        guide: "/guide/network",
        sources: [e2b + "network/internet-access"],
      },
      {
        topic: ["Credentials", "認証情報"],
        kumoba: secrets,
        other: [
          "Store a named secret and reference it in a network rule. The egress proxy injects it into matching HTTPS requests.",
          "保存したシークレットを通信ルールから参照し、送信プロキシが対象のHTTPSリクエストに挿入します。",
        ],
        guide: "/guide/secrets",
        sources: [e2b + "secrets"],
      },
      {
        topic: ["Computer use", "画面操作"],
        kumoba: desktop,
        other: [
          "E2B Desktop offers screenshots, keyboard and mouse input and VNC streaming in a browser.",
          "E2B Desktopで画面取得、キーボードとマウスの操作、ブラウザでのVNC配信ができます。",
        ],
        guide: "/guide/desktop",
        sources: [e2b + "use-cases/computer-use"],
      },
      {
        topic: ["Integration", "連携"],
        kumoba: cli,
        other: [
          "JavaScript and Python SDKs and a CLI. Check template and session APIs when porting an existing agent.",
          "JavaScriptとPythonのSDK、CLI。移行時はテンプレートとセッションのAPIを確認してください。",
        ],
        guide: "/getting-started",
        sources: ["https://github.com/e2b-dev/E2B", e2b + "cli"],
      },
      {
        topic: ["Cost model", "費用"],
        kumoba: hostCost,
        other: [
          "Cloud bills active usage by the second with plan-specific terms. For Embed, price your own node and operations.",
          "Cloudはプランに応じて稼働時間を秒単位で課金します。Embedは自社ノードと運用費を見積もります。",
        ],
        guide: "/enterprise/aws",
        sources: ["https://e2b.dev/pricing", "https://github.com/e2b-dev/runtime/blob/main/embed/README.md"],
      },
    ],
    experiment: [
      "Start a long-running process, write a marker in memory and another on disk, then leave the session idle. Compare E2B pause with Kumoba hibernate. Check the process, both markers and reconnect time after resume.",
      "プロセスを起動し、メモリとディスクに目印を残します。E2Bの一時停止とKumobaの休止を試し、復元後のプロセス、目印、再接続時間を比較します。",
    ],
    caution: [
      "Map your template, timeout and network rules explicitly. A Kumoba pause keeps the VM resident. Mapping a pause call by name alone can leave capacity occupied.",
      "テンプレート、タイムアウト、通信ルールを個別に対応付けます。KumobaのpauseはVMをメモリに残すため、名前だけで移行すると実行枠を消費し続けます。",
    ],
  },
  daytona: {
    name: "Daytona",
    ours: [
      "Your team wants its own fleet endpoint and can operate KVM hosts or Apple silicon Macs, including upgrades and capacity planning.",
      "自社のフリートAPIを使い、KVMホストやAppleシリコン搭載Macの更新と容量計画を担当できる場合。",
    ],
    theirs: [
      "You need hosted Windows, GPU workloads or dedicated Macs, or want to attach compute to an existing Daytona organization.",
      "ホスト型のWindows、GPU、専用Macが必要な場合や、既存のDaytona組織に自社の計算資源を追加する場合。",
    ],
    note: [
      "This comparison uses Daytona v2. Older v0 deployments have different container and storage behavior. Check the migration guide before moving a workload.",
      "Daytona v2を対象にしています。v0とはコンテナやストレージの動作が異なります。移行前にガイドを確認してください。",
    ],
    rows: [
      {
        topic: ["VM isolation", "VMの分離"],
        kumoba: runtime,
        other: [
          "Daytona v2 runs Linux in Firecracker VMs. Windows and GPU sandboxes use QEMU.",
          "Daytona v2はLinuxにFirecracker VM、WindowsとGPU環境にQEMUを使います。",
        ],
        guide: "/architecture",
        sources: [daytona + "sandboxes", daytona + "migrate-from-v0"],
      },
      {
        topic: ["Operations", "運用主体"],
        kumoba: fleet,
        other: [
          "Choose a Daytona region or register your infrastructure as an organization’s BYOC region within the platform.",
          "Daytonaのリージョンを選ぶか、自社インフラを組織のBYOCリージョンとして登録します。",
        ],
        guide: "/guide/fleet",
        sources: [daytona + "regions", daytona + "bring-your-own-compute"],
      },
      {
        topic: ["Own hardware", "自社の機材"],
        kumoba: [
          "Install a daemon per host. You can run a fleet without Kubernetes and use mutual TLS for host connections.",
          "ホストごとにデーモンを配置します。Kubernetesなしでフリートを構築でき、ホスト間に相互TLSを使えます。",
        ],
        other: [
          "The documented BYOC setup uses Helm, privileged pods on amd64 KVM nodes, a proxy pool and outbound platform connections.",
          "BYOCの構成例ではHelm、amd64 KVMノード上の特権Pod、プロキシ用プール、プラットフォームへの外向き接続が必要です。",
        ],
        guide: "/guide/fleet",
        sources: [daytona + "bring-your-own-compute"],
      },
      {
        topic: ["macOS", "macOS"],
        kumoba: [
          "Supply your own Apple silicon Mac. A native macOS guest needs macOS 27 or later on the host.",
          "自社のAppleシリコン搭載Macを用意します。macOSゲストにはmacOS 27以降のホストが必要です。",
        ],
        other: [
          "Reserve dedicated Apple silicon through Daytona. The Mac reservation is billed separately from conventional Linux compute.",
          "Daytonaで専用のAppleシリコン搭載Macを予約します。通常のLinux計算料金とは異なる予約課金です。",
        ],
        guide: "/guide/macos",
        sources: [daytona + "macos-sandboxes", daytona + "billing"],
      },
      {
        topic: ["Saved state", "状態の保存"],
        kumoba: [
          "Hibernate to resume a guest later. Fork Linux guests from a running parent. A stopped disk alone cannot restore processes.",
          "休止で状態を保存し、実行中のLinuxゲストからフォークできます。停止時のディスクだけではプロセスは復元できません。",
        ],
        other: [
          "Full Linux snapshots start new sandboxes with memory and disk state. An image capture saves files only. Support varies by VM type.",
          "Linuxの完全スナップショットからメモリとディスクを復元して新規起動できます。イメージ保存はファイルのみで、対応はVMの種類によって異なります。",
        ],
        guide: "/guide/sandboxes",
        sources: [daytona + "snapshots"],
      },
      {
        topic: ["Egress", "外部通信"],
        kumoba: network,
        other: [
          "Policies are enforced outside each sandbox. Allow or block traffic by destination address or domain.",
          "環境の外側で通信ポリシーを適用し、宛先アドレスやドメインで許可・拒否を指定します。",
        ],
        guide: "/guide/network",
        sources: [daytona + "network-limits"],
      },
      {
        topic: ["Credentials", "認証情報"],
        kumoba: secrets,
        other: [
          "Project secrets use placeholders. The proxy supplies the actual credential to permitted services.",
          "プロジェクトのシークレットはプレースホルダーで扱い、プロキシが許可されたサービスに実際の値を渡します。",
        ],
        guide: "/guide/secrets",
        sources: [daytona + "secrets"],
      },
      {
        topic: ["Computer use", "画面操作"],
        kumoba: desktop,
        other: [
          "Computer Use provides a virtual display, screenshot and input controls, with VNC access for live viewing.",
          "Computer Useで仮想画面、スクリーンショット、入力操作を利用でき、VNCで確認できます。",
        ],
        guide: "/guide/desktop",
        sources: [daytona + "computer-use"],
      },
      {
        topic: ["Integration", "連携"],
        kumoba: cli,
        other: [
          "Daytona v2 documents TypeScript, Python and Go SDKs, a CLI and APIs for sandbox operations.",
          "Daytona v2にはTypeScript、Python、GoのSDK、CLI、サンドボックス操作APIがあります。",
        ],
        guide: "/getting-started",
        sources: [daytona + "typescript-sdk", daytona + "python-sdk", daytona + "go-sdk"],
      },
      {
        topic: ["Cost model", "費用"],
        kumoba: hostCost,
        other: [
          "Hosted compute and storage are metered separately. Retained disk and paused memory can still cost money. BYOC bills enrolled runner cores.",
          "ホスト型では計算資源とストレージは別課金です。ディスクと一時停止中のメモリにも費用が発生し得ます。BYOCは登録中のランナーのコア数で課金されます。",
        ],
        guide: "/enterprise/aws",
        sources: [daytona + "billing"],
      },
    ],
    experiment: [
      "Replay the same queue of browser tests with identical timeouts and dependencies. Measure how many complete, the 95th percentile time to a usable browser and the cost of keeping failed sessions for inspection.",
      "同じタイムアウトと依存関係で同じブラウザテスト群を実行し、完了数、ブラウザ準備時間の95パーセンタイル、失敗した環境の保管費用を測ります。",
    ],
    caution: [
      "Compare like-for-like Linux VMs and account for idle infrastructure. A reserved Mac, an enrolled runner and one active VM have different billing units.",
      "同じ条件のLinux VMを比べ、待機中のインフラも計上します。予約したMac、登録中のランナー、実行中のVMでは課金単位が異なります。",
    ],
  },
};
