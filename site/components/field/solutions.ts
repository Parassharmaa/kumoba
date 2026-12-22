import type { Local, Solution } from "@/lib/field-pages";
import type { SceneName } from "@/components/home/scenes/registry";

type Guide = {
  scene: SceneName;
  alt: Local;
  section: Local;
  lead: Local;
  steps: [Local, Local][];
  exercise: Local;
  intro: Local;
  after: Local;
  limits: [Local, Local][];
  docs: [string, Local][];
};

export const guides: Record<Solution, Guide> = {
  "self-hosted-ai-sandbox": {
    scene: "anywhere",
    alt: [
      "A laptop, server and cloud host running a sandbox",
      "サンドボックスを動かすPC、サーバー、クラウド",
    ],
    section: ["Start with one host", "まずは1台で試す"],
    lead: [
      "Your application sends commands to kumobad. A worker boots a VM per running sandbox. The guest agent executes the command and streams output back over a VM socket.",
      "アプリからkumobadにコマンドを送ると、ワーカーが実行環境ごとにVMを起動します。ゲストエージェントがコマンドを実行し、VMソケット経由で出力を返します。",
    ],
    steps: [
      [
        ["Choose a host", "ホストを選ぶ"],
        [
          "Use Linux with access to /dev/kvm or an Apple silicon Mac running macOS 14 or later. Check nested virtualization before renting a cloud VM.",
          "/dev/kvmを利用できるLinuxか、macOS 14以降のAppleシリコン搭載Macを使います。クラウドVMでは契約前にネストされた仮想化への対応を確認します。",
        ],
      ],
      [
        ["Pick a lifetime", "使い捨てか継続利用かを決める"],
        [
          "Use run for an isolated evaluation. For a coding session, create a sandbox and start it. Stop keeps its disk, while hibernation on supported hosts also keeps processes.",
          "単発の評価にはrunを使います。継続して作業する場合は環境を作成して起動します。停止するとディスクが残り、対応ホストでは休止するとプロセスも残ります。",
        ],
      ],
      [
        ["Measure before scaling", "増設前に測る"],
        [
          "Run representative jobs together. Track time to first command, free disk, running slots and 429 capacity responses. Add a fleet endpoint when a single host cannot absorb the queue.",
          "実際に近いジョブを並列実行し、最初のコマンドまでの時間、空き容量、実行枠、429応答を測ります。1台で処理しきれなくなったらフリートを追加します。",
        ],
      ],
    ],
    exercise: ["Run a disposable evaluation", "使い捨て環境で評価する"],
    intro: [
      "With the default image installed and kumobad running, execute Python with outbound traffic blocked. Then inspect the host’s remaining capacity.",
      "標準イメージをインストールし、kumobadを起動します。外部通信を遮断してPythonを実行し、ホストの残り容量を確認します。",
    ],
    after: [
      "Expect 42 on stdout. The one-shot sandbox is removed when the command finishes. Save results on the host before using this pattern for longer jobs.",
      "標準出力は42です。コマンド終了時に環境は削除されます。長いジョブでは必要な結果を終了前にホスト側に保存してください。",
    ],
    limits: [
      [
        ["A fleet routes requests", "フリートはリクエストを振り分ける"],
        [
          "Each ID points back to the host that owns the disk. Adding hosts increases capacity. It does not replicate running state or provide automatic disaster recovery.",
          "IDはディスクを持つホストを指します。増設で容量は増えますが、実行状態の複製や障害時の自動復旧は別途必要です。",
        ],
      ],
      [
        ["Price idle hours too", "待機中の費用も計上する"],
        [
          "Compare completed jobs per billed host-hour. Hibernation frees a running slot, but a cloud host still incurs charges while it stays online.",
          "ホストの課金時間あたりの完了件数で比較します。休止で実行枠が空いても、クラウドのホストが稼働していれば課金は続きます。",
        ],
      ],
      [
        ["When to use a managed service", "マネージドサービスを選ぶ場合"],
        [
          "For sporadic jobs or a team without a host operator, compare managed pricing against the cost of keeping the minimum fleet available.",
          "利用が断続的な場合や運用担当者がいない場合は、最小台数の維持費とマネージドサービスの料金を比較してください。",
        ],
      ],
    ],
    docs: [
      ["/install", ["Install Kumoba", "インストール"]],
      ["/guide/fleet", ["Run a fleet", "フリートの運用"]],
      ["/enterprise/aws", ["Estimate AWS costs", "AWS費用を試算"]],
    ],
  },
  "private-ai-agents": {
    scene: "boundary",
    alt: [
      "Connections crossing selected openings in a VM boundary",
      "許可した接続だけがVMの境界を通過する様子",
    ],
    section: ["Choose what can leave the VM", "VMの外に出せる情報を決める"],
    lead: [
      "A private host controls where the code runs. A model provider, package registry or preview recipient may still receive data. Map each path before giving an agent real work.",
      "自社ホストで実行しても、モデル提供元、パッケージレジストリ、プレビューの閲覧者にデータが渡る場合があります。実際の作業を任せる前に経路を確認します。",
    ],
    steps: [
      [
        ["Keep the API private", "APIを非公開にする"],
        [
          "Use the local Unix socket or restrict a remote listener with a firewall, TLS and a bearer token. Require client certificates for remote callers where appropriate.",
          "ローカルのUnixソケットを使うか、リモート接続をファイアウォール、TLS、トークンで制限します。必要に応じてクライアント証明書も要求します。",
        ],
      ],
      [
        ["Start closed", "最初は通信を遮断する"],
        [
          "The default policy is open. Start with blocked for offline work. For an API client, allow only its HTTPS destinations. A hostname rule does not limit what data an agent sends to that host.",
          "既定値はopenです。オフライン作業にはblockedを使い、API連携時は必要なHTTPS宛先だけを許可します。ホスト名の制限だけでは送る内容を制限できません。",
        ],
      ],
      [
        ["Limit credentials", "認証情報の権限を絞る"],
        [
          "Give the guest a placeholder. The host proxy injects the credential into matching HTTPS requests. Use narrow permissions because the agent can still exercise those permissions.",
          "ゲストにはプレースホルダーを渡します。ホストのプロキシが対象のHTTPSリクエストに認証情報を挿入します。エージェントがその権限を行使できるため、最小限に絞ります。",
        ],
      ],
    ],
    exercise: ["Verify a policy change", "ポリシーの変更を確認する"],
    intro: [
      "With kumobad running, create a temporary guest and allow one public API. Check the effective policy before passing in a credential. This example needs no token for the external service.",
      "kumobadで一時的な環境を作り、公開APIを1つだけ許可します。認証情報を渡す前に設定を確認します。外部サービスのトークンは不要です。",
    ],
    after: [
      "Look for api.github.com in the returned network settings. Before rollout, test an allowed and a denied connection with your workload and check the host access log for both decisions.",
      "返された通信設定でapi.github.comを確認します。本番導入前には許可先と拒否先の両方に接続し、アクセスログで判定を確認してください。",
    ],
    limits: [
      [
        ["Private staging apps", "社内の検証環境"],
        [
          "Private addresses are blocked by default. An operator must explicitly permit the required intranet destination. Keep metadata endpoints blocked and confirm the DNS result before rollout.",
          "プライベートアドレスは既定で遮断されます。必要な社内宛先だけを運用者が明示的に許可します。メタデータへの通信は禁止のままにし、DNSの結果も確認します。",
        ],
      ],
      [
        ["Preview links carry access", "プレビューリンクの管理"],
        [
          "Use short-lived watch-only links. Previews share a browser origin. Use separate browser profiles when viewing pages from different trust domains.",
          "短期間の閲覧専用リンクを使います。プレビューはオリジンを共有するため、信頼範囲が異なるページは別のブラウザプロファイルで開いてください。",
        ],
      ],
      [
        ["Memory contains data", "メモリにもデータが残る"],
        [
          "A fork can copy active sessions and keys already in RAM. Protect checkpoints like guest disks. Keep separate fleets for mutually untrusted operators.",
          "フォークでメモリ内のセッションや鍵も複製されます。保存データをディスクと同様に保護し、互いに信頼しない運用者には別のフリートを用意します。",
        ],
      ],
    ],
    docs: [
      ["/guide/network", ["Network policies", "通信ポリシー"]],
      ["/guide/secrets", ["Use placeholders", "シークレットの設定"]],
      ["/verification", ["Formal verification", "形式検証 (Verus)"]],
      ["/guide/remote-daemon", ["Remote access", "リモート接続"]],
    ],
  },
  "browser-automation": {
    scene: "desktop",
    alt: ["A desktop agent moving between windows", "ウィンドウ間を移動するエージェント"],
    section: ["Test the outcome of a click", "クリック後の結果を検証する"],
    lead: [
      "Try the order lookup here. Use a known ID, an unknown ID and an empty field. The Bash example below repeats these cases in an isolated Chromium session.",
      "注文検索の例で、登録済みのID、未登録のID、空欄を試します。下のBashの例では同じ3ケースを隔離したChromiumで実行します。",
    ],
    steps: [
      [
        ["Empty field → REQUIRED", "空欄 → REQUIRED"],
        [
          "Clear the field and look up the order. The form must ask for an ID.",
          "入力を消して検索します。IDの入力が求められます。",
        ],
      ],
      [
        ["QA-42 → READY", "QA-42 → READY"],
        [
          "Enter the known order. Check that the result replaces the validation message.",
          "登録済みの注文を入力し、エラー表示が検索結果に変わることを確認します。",
        ],
      ],
      [
        ["QA-00 → UNKNOWN", "QA-00 → UNKNOWN"],
        [
          "Replace the ID and submit again. A previous success must disappear.",
          "別のIDで検索し、直前の成功表示が残らないことを確認します。",
        ],
      ],
    ],
    exercise: ["Run all three cases in Chromium", "Chromiumで3ケースを実行する"],
    intro: [
      "Use Bash and Python 3 on the host, a running kumobad and a current default Linux image. The script writes a local test page inside a disposable VM. It uses no external website or real order data.",
      "ホストにBashとPython 3を用意し、kumobadと新しい標準Linuxイメージを使います。使い捨てVM内にテスト用HTMLを作成します。外部サイトや実際の注文データは使いません。",
    ],
    after: [
      "The script checks the output text after each click. On a mismatch it tries to save a screenshot on the host and exits with status 1. It deletes the sandbox on exit.",
      "クリック後に出力要素の文字列を比較します。不一致の場合はホストに画面の保存を試み、終了コード1で終了します。終了時には環境を削除します。",
    ],
    limits: [
      [
        ["Selectors or coordinates?", "セレクターと座標"],
        [
          "Use stable CSS selectors for the DOM. For native dialogs, use a UI tree or screenshot and guard the next input with stateId. Observe again after stale_state.",
          "DOMには安定したCSSセレクターを使います。OSのダイアログではUIツリーや画面を取得し、stateIdで次の入力を保護します。stale_stateなら観測し直します。",
        ],
      ],
      [
        ["Keep evidence before cleanup", "削除前に証跡を残す"],
        [
          "For failing CI runs, save the current URL, a screenshot and the latest browser snapshot before deleting the VM. Remove tokens and customer data from artifacts.",
          "CI失敗時はVMの削除前にURL、画面、ブラウザのスナップショットを保存します。認証情報と顧客データは取り除いてください。",
        ],
      ],
      [
        ["Run the existing suite too", "既存のテストとの併用"],
        [
          "Keep your test runner for cross-browser matrices, retries and reports. Kumoba supplies the isolated machine. The built-in browser controls target Chromium in the Linux desktop.",
          "複数ブラウザの管理、再試行、レポートには既存のテストランナーを使います。Kumobaは隔離環境を提供し、組み込みのブラウザ操作はLinuxのChromiumを対象とします。",
        ],
      ],
    ],
    docs: [
      ["/guide/desktop", ["Desktop controls", "デスクトップ操作"]],
      ["/guide/live-view-anywhere", ["Watch a live view", "ライブビュー"]],
      ["/guide/mcp", ["Connect an MCP client", "MCP連携（英語）"]],
    ],
  },
};
