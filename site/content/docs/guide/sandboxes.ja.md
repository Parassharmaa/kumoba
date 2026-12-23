---
title: サンドボックスで作業する
description: VMサンドボックスを作成・起動し、コマンドの実行やファイルの受け渡しを行う方法です。停止・削除や別ホストへの移動も扱います。
---

インストールしたパッケージやファイル、起動したサーバーをコマンドの実行後も使うには、サンドボックスを作成します。停止やデーモンの再起動を挟んでも、削除するまでディスクは保持されます。

始める前に、[kumobaをインストールして`kumobad`を起動](/ja/getting-started)しておきます。

## サンドボックスを作成して起動する

1. `default`イメージからサンドボックスを作成します。あとから探せるようにラベルを付けます。

   ```sh
   id=$(kumoba create --image default --labels project=demo -q)
   ```

   `-q`はIDだけを出力します。作成直後のサンドボックスは停止状態です。

2. 起動します。

   ```sh
   kumoba start "$id"
   ```

3. あとからラベルで探します。

   ```sh
   kumoba list --label project:demo
   ```

   検索時は`key:value`と書きます。作成時の`key=value`とは書式が異なります。

## コマンドを実行する

対話型の端末を開くには[`kumoba shell`](/ja/guide/shell)を使います。単発のコマンドは次のように実行します。

```sh
kumoba exec "$id" -- pip install requests
kumoba exec "$id" --cwd /workspace --env DEBUG=1 -- python3 app.py
kumoba exec "$id" --user kumoba -- whoami
```

`--user`を指定しない場合、コマンドはrootとして実行されます。`default`イメージにはデスクトップを所有する`kumoba`ユーザーがいます。

> [!TIP]
> **バックグラウンドプロセス。** `exec`でコマンドの実行が終わると、そのコマンドが起動したプロセスも停止します。サーバーを動かし続けるには`setsid`で起動します。
>
> ```sh
> kumoba exec "$id" -- sh -c 'cd /workspace && setsid python3 -m http.server 8000 > /dev/null 2>&1 < /dev/null &'
> ```

## ファイルを受け渡す

```sh
kumoba write-file "$id" --path /workspace/data.csv content=@./data.csv
echo 'print("hi")' | kumoba write-file "$id" --path /workspace/hi.py
kumoba list-files "$id" --path /workspace
kumoba read-file "$id" --path /workspace/out.png -o out.png
```

`content=@file`を指定するとローカルファイルを読み込みます。省略すると`write-file`は標準入力から読み込みます。親ディレクトリがなければ`--user`として作成し、`--user`を省略するとrootで作成するので、`--path /workspace/src/app/main.py`も事前の`mkdir`なしで書き込めます。`--user`を指定したファイル操作は、補助グループも含めて`exec --user`と同じ権限を持ちます。作成されるディレクトリの所有者、グループ、モードと制限は[Files](/http-api#files)を参照してください。

## 停止・再起動・削除する

```sh
kumoba stop "$id"      # the VM shuts down, the disk stays
kumoba start "$id"     # boots again with the same disk
kumoba delete "$id"    # removes the sandbox and its disk
```

CLIで作成したサンドボックスは手動で停止するまで動作し続けます。操作がない状態が15分続いたら停止するには`--auto-stop-minutes 15`を指定します（SDKでは既定値）。停止から1時間後にkumobadで自動削除するには`--auto-delete-minutes 60`を指定します。自動削除を解除するには、`update`に`--auto-delete-minutes null`を指定します。

x86_64 Linuxホストでは、`create`または`update`に`--auto-hibernate-minutes 10`を指定すると、操作がない状態が10分続いたときにメモリを保存して休止します。`0`に戻すまで自動停止よりも優先されます。コマンドの実行中、シェルやプレビューの接続中、ファイルの転送中は休止しません。次のコマンドで実行を再開します。自動削除の時間は休止時点から数え、再開しないまま期限が来るとディスクと保存したメモリを削除します。

進行中の操作を中断せずに手動で休止するには、`hibernate`に`--if-idle-for-ms 0`を指定します。正の値を指定すると、そのミリ秒数以上操作がない場合にのみ休止します。

kumobadは作成・起動・停止・削除の日時と停止理由を記録します。削除後も含め、記録の保持期間は72時間です。

```sh
kumoba events
```

出力された`nextCursor`を`--cursor`に渡すと、続きのイベントだけを表示できます。停止中のサンドボックスでは、kumobadの再起動後も`kumoba get`で`stoppedAtMs`を確認できます。

## 一時停止、休止、フォークと接続

手動で休止したゲストも、コマンド、シェル、ファイル操作で復元できます（復元には実行枠が必要です）。**`kumoba stop`で保存済みメモリは破棄されます。** [アップグレードの前に作業内容を保存してください](/ja/guide/upgrade)。

| ゲストとホスト | 利用できる機能 |
| --- | --- |
| x86_64のLinux上のLinuxゲスト（KVM） | 一時停止、休止、フォーク、自動休止。[フリート](/ja/guide/fleet)では、信頼できる互換ホスト間でメモリを含む移動やフォークもできます。 |
| arm64のLinux（KVM）またはAppleシリコン（Hypervisor.framework）上のLinuxゲスト | 同梱ライブラリでローカルの一時停止、休止、フォークができます。休止とフォークにはカーネルのGICv3（AppleシリコンではmacOS 15以降）が必要です。 |
| [Appleシリコン上のmacOSゲスト](/ja/guide/macos) | 一時停止と再開ができます。保存に対応する構成ならAPFS上で休止し、同じMacで復元できます。Macの識別情報が重複するためフォークはできません。 |

- 一時停止（`kumoba pause`）はメモリと実行枠を保持します。休止（`kumoba hibernate`）はメモリをディスクに保存して両方を解放し、`kumoba resume`で再開できます。
- ゼロだけのページを省いて書き込みをまとめるため、Chromiumを開いた2 GiB / 2 vCPUのx86_64 KVM環境では休止約4.0秒、復元約232ミリ秒、フォーク約4.1秒が目安です（ストレージやメモリ使用量で変動します）。
- ライブビューがプレビューリンクから再接続すると休止中のサンドボックスが復元されるため、休止状態を保つには先にライブビューを閉じてください。

### フォークの挙動とセキュリティ

x86_64のLinuxでは、休止からの復元時とフォーク時にVM世代IDを更新し、ゲストカーネルに乱数生成器のシード更新を通知します（同梱のARMカーネルにはVMGenIDドライバーがありません）。一時停止と再開ではIDは変わりません。子サンドボックスではゲストエージェントが新しいエントロピーを追加し、元のマシンIDが空でなければ更新します。

> [!WARNING]
> フォークでは、鍵、TLSセッション、乱数生成器やUUID生成器の内部状態など、プロセスのメモリにある情報もコピーされます。カーネルが通知を処理する前にプロセスが動き出すことがあります。機密情報を扱うアプリケーションはフォーク後に子ごとに起動するか、再開前にシード更新と鍵・セッションの再生成を行ってください。

### ホストフォルダーとマウント

ホストフォルダーをマウントしたまま休止・フォークできるのはx86_64のLinuxホストに限られます（非特権ユーザーで動くワーカー、Landlock ABI 3以降、作成日時を記録するファイルシステムが必要です）。`SandboxConfig.mounts`または停止中の`set_mounts`で、ランタイム保存先と重ならない正規化パスを`/workspace`配下にマウントします（HTTP APIでは指定できません）。

- **書き込みの共有**: 親とすべての子が同じフォルダーを共有するため、**書き込み可能なフォルダーへの変更はホストと全コピーに反映されます**。共有入力は読み取り専用にし、排他アクセスが必要なアプリはフォーク前に停止してください。
- **復元時の条件**: 元のフォルダーとファイルをそのまま残してください。復元時は開いていたファイルの同一性とオフセットを引き継ぎますが、ホスト側の編集は元に戻りません。削除済みファイルは休止・フォーク前に閉じ、保存メモリを破棄してマウントを変更する場合は先にサンドボックスを停止してください。入れ子のマウント、ハードリンク、特殊ファイル、拡張属性には非対応です。

### 接続の扱い

`pause`では相手側でタイムアウトしない限り接続が維持されます。`hibernate`からの復元時や`fork`の子サンドボックスでは、待ち受けソケットは残りますがクライアントは再接続が必要です（親の接続は維持されます）。中断したコマンドや転送をやり直す前に進捗を確認してください。

## 別のホストに移す

停止中のサンドボックスを別のホストに移すには、元のホストでエクスポートし、移動先でインポートします。

```sh
kumoba export "$id" -o sandbox.kumoba
KUMOBA_URL=https://other-host:7788 kumoba import content=@sandbox.kumoba
```

アーカイブにはディスク、ラベル、設定が含まれます。移動先では新しいIDが付与され、停止状態で作成されます。[フリートでの移動](/ja/guide/fleet#サンドボックスを別のホストへ移す)では、`kumobad fleet move`がエクスポートとインポートの両方を実行し、移動元を削除します。

すべてのサンドボックスを削除するには次のコマンドを使います。

```sh
for id in $(kumoba list -q); do kumoba delete "$id"; done
```
