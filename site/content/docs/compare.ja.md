---
title: kumobaとE2B、Docker、Firecrackerなどの比較
description: kumobaとE2B、Daytona、microsandbox、Docker、Firecracker、Lumeを、分離、動く場所、macOS対応、デスクトップ、通信制御、シークレットで比べます。
---

kumobaは、各サンドボックスを独自のカーネルを持つVMとして、自分で動かすマシン(Apple silicon MacかKVMが使えるLinuxサーバー)の上でアカウントなしに動かします。defaultイメージにはLinuxデスクトップが入っていて、エージェントは普通のCLIコマンドでそれを操作し、人はその様子をブラウザで見られます。

自社のAWSやオンプレミスでの導入には、[法人向けの導入支援と長期サポート](/ja/enterprise)を利用できます。[AWSの月額費用を試算](/ja/enterprise/aws)できます。

[KumobaとE2Bの詳細比較](/ja/alternatives/e2b) · [KumobaとDaytona v2の詳細比較](/ja/alternatives/daytona)

## 一覧

| | kumoba | E2B | Daytona v2 | microsandbox | Dockerのコンテナ | Firecracker | Lume |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 分離 | 独自のカーネルを持つVM | サンドボックスごとのFirecrackerのmicroVM | LinuxはFirecracker、WindowsとGPUはQEMUのVM | 独自のLinuxカーネルを持つmicroVM | コンテナはホストのカーネルを共有 | LinuxのKVM上のmicroVM | AppleのVirtualization framework上のVM |
| 動く場所 | ノートPC、サーバー、クラウド | E2Bのクラウド、または自分のホスト | Daytonaのリージョンまたは自社のBYOC環境 | 自分のマシン。マネージドクラウドを準備中 | Dockerが動く任意のマシン | 自分で用意したLinuxホスト | 自分のMac |
| セルフホスト | 可能。アカウント不要 | 可能: E2B Embed。E2Bのアカウント不要 | 自社の計算資源をDaytonaに接続 | 可能。クラウドのアカウント不要 | 可能 | 可能 | 可能 |
| ホストOS | macOS 14以降(Apple silicon)、KVMが使えるLinux | Embed: ハードウェア仮想化が使えるLinux | BYOCではamd64のKVMノード | macOS(Apple silicon)、KVMが使えるLinux、Windows | Linux。Docker DesktopでmacOSとWindowsも | KVMが使えるLinux | macOS 13以降(Apple silicon) |
| ゲストOS | Linux。ホストがmacOS 27以降のApple silicon MacならmacOSも | Linux | Linux、Windows、macOS、GPU環境 | Linux | LinuxコンテナとWindowsコンテナ | Linux | macOS、Linux |
| エージェント用のデスクトップ | defaultイメージに内蔵: スクリーンショット、UIツリー、クリック、入力、キー操作のCLIコマンド、スクリーンショット、アクセシビリティツリー、クリック、入力、キー操作のSDKメソッド、ブラウザのライブビュー | E2B Desktop: マウス、キーボード、スクリーンショットのAPIを持つLinuxデスクトップ。VNCで配信 | Computer UseとVNC | ハウツーガイドでVNCデスクトップを自分で構築 | 記載なし | 記載なし | ネイティブのビューアかVNC。エージェントはCua Driverで操作 |
| 外向き通信の制御 | `open`、`allowlist`(ホスト名、ワイルドカード、IP、ポート)、`blocked`。動作中にも変更可能。すべての接続を記録 | オンかオフ、およびIP、範囲、ドメインの許可リストと、IPと範囲の拒否リスト。動作中にも変更可能 | アドレスやドメインごとに通信を許可・拒否 | デフォルトで公開インターネットに接続でき、プライベートアドレスとメタデータのアドレスは遮断。許可リストかネットワークなし | `--network none`でネットワークを止める | 記載なし | NATかブリッジ接続。許可リストは記載なし |
| シークレット | ゲストはプレースホルダーだけを持ち、許可したホストへのHTTPSリクエストにkumobadが本当の値を入れる | 保存したシークレットを、外向き通信のプロキシが該当するHTTPSリクエストに入れる | 環境内のプレースホルダーをプロキシで置換 | ゲストにはプレースホルダー。許可したホスト宛てのとき、ゲストの外で値に置き換える | Swarmのシークレット。コンテナ内にファイルとしてマウント | 記載なし | 記載なし |
| インターフェース | CLI、TypeScript SDK、Rustクレート、HTTP API、MCPサーバー、エージェントスキル | JavaScriptとPythonのSDK、CLI | TypeScript、Python、GoのSDK、CLI、API | CLI、TypeScript、Rust、Python、Go、RubyのSDK、MCPサーバー、エージェントスキル | CLI、Engine API、GoとPythonのSDK | ホスト上のAPI(OpenAPI) | CLI、ローカルのHTTP API、MCPサーバー |
| ライセンス | Apache-2.0 | Apache-2.0(SDKとランタイム) | マネージドサービス。BYOCはランナーのコアごとに課金 | Apache-2.0 | Docker Engine: Apache-2.0 | Apache-2.0 | MIT |

「記載なし」は、そのプロジェクト自身のドキュメントに見つからなかったという意味です(2026年12月時点)。kumobaはアルファ版で、APIとCLIは0.xのリリース間で変わる可能性があります。

## kumobaとE2Bの違い

E2Bは、エージェントのコードを自社のクラウドのFirecracker microVMで動かすサービスで、JavaScriptとPythonのSDKがあります。ランタイムはApache-2.0で、E2B Embedを使うと、ハードウェア仮想化が使えるLinuxマシン1台でE2Bのアカウントなしにすべてを動かせます。どちらも、外向き通信の許可リスト、サンドボックスの外で入れるシークレット、コンピューター操作用のデスクトップをドキュメントに載せています。kumobaはApple silicon Macでも動き、そこでmacOSのサンドボックスも動かせます。セルフホストの場合、E2B Embedは設計上1台のマシンで動きますが、kumobaは[フリート](/ja/guide/fleet)で複数のホストにサンドボックスを分散できます。E2Bは、メモリごとのサンドボックスの一時停止と、動いているサンドボックスのフォークをドキュメントに載せています。

## kumobaとDaytonaの違い

Daytona v2ではLinuxゲストにFirecrackerを使い、Windows、GPU、専用Macの環境も提供します。BYOCは自社ホストをDaytonaに接続する方式です。KumobaではAPIとホストの両方を自社で運用します。[導入形態と料金を比較](/ja/alternatives/daytona)できます。

## kumobaとmicrosandboxの違い

microsandboxは設計がもっとも近いツールです。独自のLinuxカーネルを持つmicroVMをローカルで動かすランタイムで、Apple silicon Mac、KVMが使えるLinux、Windowsで動きます。libkrunを採用しており(一方kumobaはVerusで形式検証された独自のRust製VMMを内蔵しています)、OCIイメージを動かし、デーモンなしでSDKからサンドボックスを起動します。マネージドクラウドも準備中です。kumobaと同じく、許可リストとプレースホルダーによるシークレットをドキュメントに載せています。kumobaのCLIとTypeScript SDKはデーモンを通す方式で、共通のHTTP API、署名付きのブラウザ用リンク、複数ホストのフリートを使えます。さらに、エージェントがCLIで操作できる[デスクトップ](/ja/guide/desktop)と、Mac上のmacOSのサンドボックスがあります。

## kumobaとDockerの違い

Dockerのコンテナはホストのカーネルを共有します。これはDocker自身のドキュメントにも書かれています。kumobaのサンドボックスは独自のカーネルを持つVMで、サンドボックスごとの[ネットワークのルール(英語)](/guide/network)、ゲストから見えない[シークレット(英語)](/guide/secrets)、デスクトップがそろっています。信頼できるコードなら、多くの場合コンテナで足り、Dockerのほうが手軽です。DockerにはDocker Sandboxesもあります。コーディングエージェントをmacOS、Windows、Linux上のローカルのmicroVMで動かし、ネットワークポリシーと、ホストのプロキシが入れる認証情報を備えています。利用にはDockerへのサインインが必要です。

## kumobaとFirecrackerの違い

Firecrackerは仮想マシンモニタです。LinuxのKVMでmicroVMを起動し、設定用のAPIをOpenAPIの仕様で提供します。部品として使うもので(E2Bのランタイムも使っています)、イメージ、ネットワークのルール、ゲストでコードを実行する方法は自分で用意します。kumobaはLinux KVMとmacOSのHypervisor.frameworkの両方で動くVerus検証済みの独自Rust製VMMを内蔵し、その上にデーモン、CLI、SDK、イメージ、ネットワークのルール、シークレット、デスクトップを加えています。Linuxで自分のサンドボックス基盤を作るなら、Firecrackerがその下の層になります。

## kumobaとLumeの違い

Lumeは、AppleのVirtualization frameworkを使って、Apple silicon MacでmacOSとLinuxのVMを動かします。kumobaもmacOSのサンドボックスには同じframeworkを使っています。LumeはAppleの復元イメージからmacOSのVMを作り、CLI、ローカルのHTTP API、MCPサーバーを提供します。macOSのVMだけが目的なら、Lumeのほうができることが多いです。macOS 13以降で動き、共有フォルダ、クローン、SIPの変更をドキュメントに載せています。一方、kumobaのmacOSのサンドボックスはホストにmacOS 27以降が必要で、ライブビューはあってもスクリーンショットや入力のコマンドはなく、APFS上で休止して同じMacで復元できます。macOSゲストではフォークとホストフォルダーのマウントはできません。同じAPIでLinuxサーバー上のLinuxサンドボックスも、ネットワークのルールやシークレットと一緒に動かしたい場合はkumobaが合います。

## ほかのツールを選ぶべきとき

- **マシンを運用したくない**: kumobaには、自分でインストールして更新する、ハードウェア仮想化が使えるホストが必要です。E2BやDaytonaのようなホスティング型のサービスなら、その運用を任せられます。
- **macOSが必要だがApple silicon Macがない**: Daytonaにはホスティング型のmacOSサンドボックスがあります。
- **Mac上のmacOSのVMだけが必要**: 現時点では、Lumeのほうがkumobaより多くをカバーしています。
- **自分で書いた信頼できるコードを動かす**: Dockerのコンテナのほうが手軽です。
- **Linuxで自分のサンドボックス基盤を作る**: Firecrackerがその土台になります。
- **WindowsのホストやWindowsのゲストが必要**: microsandboxはWindowsのホストで動き、DaytonaにはWindowsのサンドボックスがあります。kumobaのホストはmacOSとLinux、ゲストはLinuxとmacOSです。
- **今すぐ安定したAPIが必要**: kumobaはアルファ版です。依存する用途では`KUMOBA_VERSION`でバージョンを固定してください。

kumobaを試すには[はじめに](/ja/getting-started)を参照してください。詳しくは[よくある質問](/ja/faq)と[セキュリティモデル(英語)](/security)にあります。

## 出典

ほかのプロジェクトについての記述は、それぞれのドキュメントとリポジトリに基づいています(2026年12月時点)。

- E2B: [README](https://github.com/e2b-dev/E2B)、[E2B runtime](https://github.com/e2b-dev/runtime)、[E2B Embed](https://github.com/e2b-dev/runtime/blob/main/embed/README.md)、[ドキュメント](https://docs.e2b.dev)、[インターネット接続](https://docs.e2b.dev/network/internet-access)、[シークレット](https://docs.e2b.dev/secrets)、[コンピューター操作](https://docs.e2b.dev/use-cases/computer-use)、[CLI](https://docs.e2b.dev/cli)、[永続化](https://docs.e2b.dev/sandbox/persistence)、[フォーク](https://docs.e2b.dev/sandbox/fork)
- Daytona v2: [Sandboxes](https://www.daytona.com/docs/sandboxes), [BYOC](https://www.daytona.com/docs/bring-your-own-compute), [Computer Use](https://www.daytona.com/docs/computer-use), [Network limits](https://www.daytona.com/docs/network-limits), [Secrets](https://www.daytona.com/docs/secrets), [Billing](https://www.daytona.com/docs/billing), [v0 migration](https://www.daytona.com/docs/migrate-from-v0)
- microsandbox: [README](https://github.com/superradcompany/microsandbox)、[紹介](https://docs.microsandbox.dev/getting-started/introduction)、[ネットワーク](https://docs.microsandbox.dev/networking/overview)、[シークレット](https://docs.microsandbox.dev/sandboxes/secrets)、[VNCデスクトップのガイド](https://docs.microsandbox.dev/how-to/development/vnc-desktop)
- Docker: [Docker Engine](https://docs.docker.com/engine/)、[Docker Desktop](https://docs.docker.com/desktop/)、[Engineのセキュリティ](https://docs.docker.com/engine/security/)、[noneネットワークドライバ](https://docs.docker.com/engine/network/drivers/none/)、[Swarmのシークレット](https://docs.docker.com/engine/swarm/secrets/)、[Engine APIとSDK](https://docs.docker.com/reference/api/engine/sdk/)、[Docker Sandboxes](https://docs.docker.com/ai/sandboxes/)、[Docker Sandboxesの分離](https://docs.docker.com/ai/sandboxes/security/isolation/)、[Docker Sandboxesのインストール](https://docs.docker.com/ai/sandboxes/install/)、[Docker Sandboxesを始める](https://docs.docker.com/ai/sandboxes/get-started/)
- Firecracker: [README](https://github.com/firecracker-microvm/firecracker)
- Lume: [README](https://github.com/trycua/cua/tree/main/libs/lume)、[Cuaのリポジトリとライセンス](https://github.com/trycua/cua)、[ドキュメント](https://cua.ai/docs/lume)、[VMの管理](https://cua.ai/docs/lume/guides/manage-vms)、[CLIリファレンス](https://cua.ai/docs/lume/reference/cli)、[Lume VMでのCua Driver](https://cua.ai/docs/cua-driver/guides/vms-and-remote)
