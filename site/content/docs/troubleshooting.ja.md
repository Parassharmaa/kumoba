---
title: トラブルシューティング
description: kumobaのよくあるエラーの対処法です。ゲストカーネルや/dev/kvm、kumobadに接続できない、TLS、容量やディスク不足、macOSサンドボックスの問題を扱います。
---

## ゲストカーネルライブラリ（`libkrunfw`）が見つからない

現在のリリースにはゲストカーネル（`libkrunfw`）が含まれます。再インストールして、`KUMOBAD_LIBKRUNFW`が古いファイルを指していないか確認してください。

## `/dev/kvm`に書き込めない(Linux)

kumobadにはKVMが必要です。自分のユーザーを`kvm`グループに追加して、再ログインします:

```sh
sudo usermod -aG kvm "$USER"
```

クラウドのVMでは、インスタンスタイプがネストされた仮想化に対応しているか確認してください。

## インストーラーがイメージを展開できない

ディスクの空き容量が不足しています。`default`イメージの展開には約2GB必要です。空き容量を確保してから、インストーラーをもう一度実行してください。途中まで書き込まれたファイルはインストーラーが削除します。

## Macで`default`イメージが2GBより大きい

`du -h ~/.kumoba/images/default.raw`が約4.7GBを示す場合、そのイメージは古いインストーラーで展開されたものです。APFSが、イメージの中身1.5GBに加えて約3GBのゼロを保存しています。インストーラーをもう一度実行してください:

```sh
curl -fsSL https://kumoba.dev/install.sh | bash
```

数秒でゼロの領域をその場で解放し、イメージの中身は1バイトも変わりません。既存のサンドボックスはそれぞれ自分のコピーオンライトのディスクを持つので、そのまま動きます。新しいサンドボックスには、kumobadがイメージの新しいコピーを作ります。

## `kumoba: Cannot reach kumobad`と表示される

kumobadが起動していないか、CLIが別の場所を見ています。`kumobad`で起動してください。独自の設定でkumobadを動かしている場合は、`KUMOBA_URL`と`KUMOBA_TOKEN`でCLIの接続先を指定します。この場合、CLIは終了ステータス3で終わります。

## `No kumobad token`と表示される

kumobadは初回の起動時に`~/.kumoba/token`を作ります。一度起動するか、`KUMOBA_TOKEN`を設定してください。

## デスクトップのリンクが開かない、またはkumobadが`preview_listen_skipped`を記録する

ポート7789を別のプログラムが使っているため、ブラウザ用のリンクを提供できません。ポートを空けるか、別のポートを指定します: `KUMOBAD_PREVIEW_LISTEN=127.0.0.1:7790 kumobad`。ポート7788が使われているときは`listen_skipped`が記録されますが、CLIとSDKはソケット経由で動作し続けます。

## kumobadが応答しなくなり、`connections_full`を記録する

そのリスナーの接続枠がすべて使われています。クライアントが多いか、開いたままのシェル、ライブビュー、WebSocketが枠を使っています。新しい接続は、どれかが閉じるまで待ちます。使っていないものを閉じるか、kumobadのオープンファイル数のハード上限(`ulimit -Hn`、systemdでは`LimitNOFILE=`)を上げてください。各リスナーはその8分の1を使います。

## `is not a loopback address, so kumobad serves it only over TLS`と表示される

kumobadがループバック以外のアドレスで待ち受けるのはTLSのときだけです。`KUMOBAD_TLS_CERT`と`KUMOBAD_TLS_KEY`を指定するか、`127.0.0.1`で待ち受けます。[別のマシンでサンドボックスを動かす](/ja/guide/remote-daemon)を参照してください。

## `TLS with kumobad ... failed`や`closed the TLS connection`と表示される

- **`invalid peer certificate: UnknownIssuer`**（TypeScript SDKでは`unable to verify the first certificate`）: クライアントがデーモンの証明書を信頼していないか、ホスト名・IPが証明書に含まれていません。署名したCAを`KUMOBA_CA_FILE`に指定してください。
- **`CertificateRequired` / `UnknownCA`**: デーモンがクライアント証明書を要求しています。`KUMOBAD_TLS_CLIENT_CA`が署名した証明書と鍵を`KUMOBA_CERT_FILE`と`KUMOBA_KEY_FILE`に指定してください。

kumobadは拒否したハンドシェイクを`tls_refused`として10秒に1行まで記録します（`suppressed`は省略した件数です）。

## `the sandbox started with its network blocked; stop it to turn the network on`と表示される

kumobad 0.11と0.12では、ネットワークを`blocked`にして起動したサンドボックスのネットワークを起動中に有効にできません。[アップグレード](/guide/upgrade)するか、`kumoba stop <id>`、`kumoba update`、`kumoba start <id>`の順に実行してください。それより新しいkumobadは、起動中のサンドボックスのネットワークをどのモードからでもすぐに変更します。0.10以前のkumobadは、起動中のサンドボックスへのネットワークの変更をすべて`stop the sandbox before changing its network`で拒否します。

## `this sandbox's image has no shell support`と表示される

kumoba 0.3より前のイメージから作られたサンドボックスです。アップグレードしてから、新しいイメージでサンドボックスを作り直してください。

## `shell is interactive: use the kumoba CLI 0.3 or later`と表示される

お使いのCLIは`kumoba shell`に対応する前のバージョンです。インストーラーか`npm install -g kumoba@latest`で最新版をインストールしてください。

## `the new network reaches none of the hosts of secret ...`と表示される

新しいネットワークがサンドボックスのシークレットのどれかのホストに1つも届かないため、kumobadは元のネットワークのままにしました。それでも狭めるには、`kumoba update`に`--drop-unreachable-secrets`を付けてください(APIでは`"dropUnreachableSecrets": true`、TypeScript SDKでは`dropUnreachableSecrets: true`)。届かなくなるシークレットの削除と新しいネットワークの適用が1回で行われます。詳しくは[Narrow the network and drop secrets in one call](/http-api#narrow-the-network-and-drop-secrets-in-one-call)を参照してください。

## `pip install`が`externally-managed-environment`で失敗する

kumoba 0.2.2より前のイメージです。アップグレードすると、`pip install`をそのまま使えるイメージになります。

## `exec`で起動したサーバーがすぐに止まる

`exec`は、コマンドが終わるとそのコマンドが起動したプロセスも止めます。動かし続けるプロセスは`setsid`で起動してください。

## バックグラウンドのプロセスの出力が返ってこない

コマンドが、出力を開いたままのプロセスをバックグラウンドに残しています(例: `sh -c 'make; ./server &'`)。`exec`はコマンドが終わってから 0.25 秒だけ出力を読み続け、それまでに届いた分を返して読むのをやめます。そのあとにそのプロセスが書いた分は返らず、`truncated`にも数えられません。出力は`./server > /tmp/server.log 2>&1 &`のようにファイルへ送り、そのファイルを読んでください。

## コマンドが終了ステータス141で途切れる

`kumoba exec`や`kumoba run`の出力を読む側が、途中でパイプを閉じました(例: `kumoba exec <id> -- cat big.log | head`)。パイプが閉じられたときの通常の終了ステータスです。

## macOS サンドボックスのライブビューが開かない

macOS サンドボックスで `kumoba desktop` を実行すると、`the live view did not start` と、かっこの中に理由が表示されます。

- **`kumoba-view-host is missing`**: macOS サンドボックスの画面を表示するエンジンが `kumobad` の隣にありません。インストールスクリプトはそこに置きますが、`cargo install` でビルドした `kumobad` にはありません。[リポジトリからビルドする](/ja/install#macosサンドボックスのライブビューエンジンをビルドする)か、`KUMOBAD_VIEW` に場所を設定してください。
- **`the live view needs kumobad to run inside a logged-in desktop session`**: `kumobad` を SSH から起動したか、起動時のデーモンとして動かしています。ログイン中のデスクトップセッションのターミナルから起動してください。
- **`too many live views are open on this sandbox`**: 1 つの macOS サンドボックスを同時に見られるページは 8 つまでです。いくつか閉じてください。

貼り付け、コピー、US 配列にない文字の入力には、サンドボックスのデスクトップに誰かがログインしている必要があります。ログイン前は何も起きず、`~/.kumoba/state/runtime/sandboxes/<id>/worker.log` に `nobody is signed in to the sandbox's desktop` と記録されます。

ページが開いて macOS のログイン画面が表示される場合、それがサンドボックスの画面です。まだ誰もログインしていません。`~/.kumoba/images/macos/password` のパスワードで `kumoba` としてログインしてください。

## サンドボックスの作成に数分かかる

kumobadがイメージをコピーしています。`kumoba info`で`diskMode`と`baseReady`を確認してください。

- **`diskMode`が`layer`または`reflink`で`baseReady: false`**: 共有ベースコピーの作成がまだ終わっていません（起動後やイメージ更新後にバックグラウンドで作成され、先に来た作成リクエストはその場で作成します）。作成完了後はミリ秒単位になります。
- **共有ベースがいつまでも用意されない**: kumobadのログを確認してください。`base_skipped`は空き容量が`KUMOBAD_MIN_FREE_DISK_MIB` + 2 GiB未満であることを示します。`base_failed`にはエラー内容が出ます。
- **`diskMode`が`copy`**: 作成のたびにイメージ全体をコピーします。レイヤーを使うには`KUMOBAD_DISK_MODE=copy`を外してください。

## `not enough free disk`（507 `disk_full`）になる

操作によって`KUMOBAD_STATE_DIR`の空き容量が`KUMOBAD_MIN_FREE_DISK_MIB`を下回るか、イメージのコピーが収まりません。kumobadは書き込み前に拒否し、TypeScript SDKは再試行不可エラーとして扱います。

- `kumoba capacity`で`disk.freeBytes`と`disk.stoppedSandboxBytes`を確認します。
- 古い停止中サンドボックスを削除します。

  ```sh
  kumoba prune-stopped --older-than-ms 86400000 --dry-run
  kumoba prune-stopped --older-than-ms 86400000
  ```

- フリート経由では`diskFullHosts`に該当ホスト名が入るため、`--host HOST_ID`を付けて削除します（[ホストのディスクを空ける](/ja/guide/fleet#ホストのディスクを空ける)）。
- Linuxでは状態ディレクトリをBtrfsまたはXFS（`reflink=1`）に置くとコピー容量をほぼ消費しません。
- `KUMOBAD_PRUNE_STOPPED_ON_DISK_PRESSURE_MS`（[設定](/configuration#daemon-kumobad)）を設定すると、拒否前に古い停止中サンドボックスを自動削除します。削除内容は`GET /v1/events`の`"reason": "disk_pressure"`で確認できます。

## `running sandbox capacity exhausted`（429 `capacity`）になる

`KUMOBAD_MAX_RUNNING`の枠（または`KUMOBAD_ADMIT_BY_MEMORY=1`時のメモリ予算）がすべて使用中です。ディスクコピー前に拒否され、`Retry-After: 5`が返ります。

`kumoba capacity`で枠数、`memoryMibInUse`、`memoryMibBudget`を確認し、次のいずれかを行います。

- 不要なサンドボックスを停止または削除する。
- `--wait-ms`（API/SDKでは`waitMs`）で空きを待つ。
- `KUMOBAD_MAX_RUNNING`を増やす（`auto`やメモリ予算利用時は`KUMOBAD_SANDBOX_MEMORY_MIB`、`KUMOBAD_SANDBOX_CPUS`、`KUMOBAD_RESERVED_MEMORY_MIB`を下げる）。

## macOS サンドボックスの起動で `running sandbox capacity exhausted` になる

Apple の制限により、1 台の Mac で同時に動かせる macOS の VM は 2 台までです。UTM や Tart など他のアプリの VM も数に入ります。macOS サンドボックスを 1 つ止めるか、他のアプリの VM を終了してから、もう一度起動してください。詳しくは[サンドボックスで macOS を動かす](/ja/guide/macos#制限)を参照してください。

## kumoba をアップグレードしたら macOS サンドボックスが起動しない

`this macOS sandbox's guest agent is from another kumoba release` は、サンドボックスのディスクにクローン時のエージェントが残っていることを示します。`kumobad macos-image` を実行してください。完成したイメージに対しては、現在のエージェントを入れ直し、それ以外はそのまま残します。それより前に作ったサンドボックスは自分のディスクに古いエージェントを持ち続けるので、必要なものを取り出してから作り直してください。[サンドボックスで macOS を動かす](/ja/guide/macos#イメージを更新する)を参照してください。

## `kumobad macos-image` が途中で止まる

もう一度実行してください。終わった段階は `~/.kumoba/images/macos/build.json` に記録されているので続きから再開し、中断したダウンロードも途中から再開します。`guest provisioning needs macOS 27 or later on the host` と表示された場合は、先に Mac 本体を macOS 27 以降に更新する必要があります。

## それでも解決しない場合

kumobadのログ、`kumoba version`の出力、OSとCPUを添えて[Issue](https://github.com/Parassharmaa/kumoba/issues)を作成してください。セキュリティの問題は公開せずに報告してください。
