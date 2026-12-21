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

x86_64のLinuxホストで`pause`を使うと、相手側でタイムアウトしない限り接続は維持されます。`hibernate`から復元したときや`fork`で作成した子サンドボックスでは、待ち受けソケットは残りますが、クライアントは再接続が必要です。親の接続は維持されます。中断したコマンドやファイル転送をやり直す前に、処理がどこまで進んだか確認してください。

ライブビューがプレビューリンクから再接続すると、休止中のサンドボックスが復元されます。休止状態を保つには、先にライブビューを閉じてください。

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
