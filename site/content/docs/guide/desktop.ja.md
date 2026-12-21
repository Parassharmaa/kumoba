---
title: デスクトップのライブビューを開く
description: サンドボックスのLinuxデスクトップとChromiumをブラウザのライブビューで見て操作し、見るだけのリンクを共有し、エージェントにCLIでデスクトップを操作させる方法です。
---

`default`イメージにはxfceデスクトップとChromiumが入っています。エージェントがスクリーンショットと入力で操作している様子を、ブラウザから見たり操作したりできます。

始める前に:

- [kumobaをインストールして`kumobad`を起動](/ja/getting-started)しておきます。
- ポート7789が空いていることを確認します。kumobadはこのポートでブラウザ用のリンクを提供します。

## ライブビューを開く

1. `default`イメージからサンドボックスを作って起動します:

   ```sh
   id=$(kumoba create --image default -q)
   kumoba start "$id"
   ```

2. デスクトップを起動し、ブラウザで開きます:

   ```sh
   kumoba desktop "$id" --user kumoba --open
   ```

   デスクトップが表示され、キーボードとマウスで操作できます。**Applications → Terminal Emulator**から、サンドボックス内のシェルを使えます。

リンクの有効期限は1時間です。期限が切れたら同じコマンドをもう一度実行してください。`--open`を付けない場合は、リンクが`url`として表示されます。

macOSのサンドボックスにも、同じコマンドで開けるライブビューがあります。違う点は[画面を見る](/ja/guide/macos#画面を見る)にまとめています。

## 複数のデスクトップを見る

デスクトップを起動してから`kumoba dashboard --open`を実行します。このデーモンで閲覧専用のストリームを利用できるデスクトップの一覧が5秒ごとに更新されます。一時停止中のサンドボックスやnoVNCのみのデスクトップは表示されません。`name`ラベルを設定するとタイルに名前が表示されます。

タイルを選ぶと拡大します。**Take control** で操作を開始し、**Back to grid** で閲覧に戻ります。

共有するには`kumoba dashboard --watch-only --json`の`url`を渡します。TypeScriptでは`await kumoba.dashboard({ watchOnly: true })`を使います。リンクを持つ人は有効期限まで、後から起動したものも含めてこのデーモンのすべての対象デスクトップを閲覧できます。既定は1時間で、`--ttl-seconds 600`で10分に変更できます。

## ライブビューの動き

接続が切れると、ビューアは再接続を試み、切断中の入力を破棄します。閲覧専用リンクは再接続後も閲覧専用です。プレビューから再接続すると休止中のゲストが復元されることがあります。休止状態を保つには、先にライブビューを閉じてください。

ライブビューはkumoba独自のビューアです。画面が変わったときだけブラウザに送るので、動きのないデスクトップでは通信量を使わず、CPUもほとんど使いません。

- **文字とウィンドウは正確に表示されます。** すべてのピクセルがデスクトップと一致します。スクロールやウィンドウのドラッグでは、新しく見えた部分だけを送ります。
- **動画やアニメーションは圧縮されます。** 再生中の動画のように変わり続ける領域は、なめらかさを保つために画質を下げて送ります。止まってから1秒ほどで、正確な表示に戻ります。
- **遅い回線では送る量を減らします。** ビューアが回線を測り、フレームレートを下げる前に、動いている領域の画質を下げます。
- **ポインタは操作している側に従います。** エージェントがポインタを動かしているときは、その動きが見えます。自分で動かしているときは、デスクトップのポインタの形が手元のポインタに表示されます。

バックグラウンドのタブには、戻ってくるまで何も送られません。

デスクトップのサイズが変わると、ライブビューも追従します。

## 入力、貼り付け、コピー

- **入力。** キーボードは入力した文字そのものを送るので、手元のキーボード配列に関係なく使えます。日本語などのIMEで変換した文字は、確定したときに送られます。サンドボックス側のキーボード配列にない文字は、最初の入力に少し時間がかかります。
- **貼り付け。** Ctrl+V（MacではCmd+V）を押します。手元のクリップボードのテキストがサンドボックスのクリップボードに入り、ライブビューが貼り付けを実行します。ターミナルにフォーカスがあるときは、ターミナル用の貼り付けショートカットを使います。
- **コピー。** MacではCmd+CまたはCmd+Xを押します。ライブビューが、フォーカスのあるアプリのコピー用ショートカットを送ります。それ以外の環境では、押したキーがそのままサンドボックスに届きます。多くのアプリではCtrl+C、ターミナルではCtrl+Shift+Cです。コピーしたテキストは手元のクリップボードに入ります。
- **メニューからコピー。** ブラウザの右クリックの「コピー」やターミナルの「編集」→「コピー」など、アプリのメニューでコピーしたあとは、ライブビュー右上の **Copy from desktop** をクリックします。サンドボックスのクリップボードのテキストが手元のクリップボードに入ります。

macOSのサンドボックスでは、どの環境から使っても、コピーと貼り付けのショートカットはCmd+C、Cmd+X、Cmd+Vとして送られます。そのため、WindowsやLinuxからはCtrl+C、Ctrl+X、Ctrl+VがControlキーとしてサンドボックスに届かず、ターミナルのコマンドをControl+Cで止めることはできません。

テキストがサンドボックスの外に出るのは、ライブビューでコピーのショートカットを押してから2秒間と、**Copy from desktop** をクリックしたときだけです。ブラウザがページにクリップボードへの書き込みを許可している必要があり、それには`https`か`localhost`が必要です。

やり取りできるのはテキストだけで、上限は200,000バイトです。

## kumobaの外で使う

ライブビューのエンジンは単体でも、Xのディスプレイがある任意のLinuxコンテナやVMで動きます。[どのコンテナでもライブビューを使う](/ja/guide/live-view-anywhere)を参照してください。

## 画面サイズを選ぶ

デスクトップは1024x768で起動します。別のサイズにするには、最初に起動するときに`--width`と`--height`を渡します。320x240から4096x4096まで選べます。

```sh
kumoba desktop "$id" --user kumoba --width 1920 --height 1080 --open
```

`kumoba desktop --json`はサイズを`width`と`height`で表示し、スクリーンショット、クリック、ライブビューはすべてそのサイズを使います。起動中のデスクトップのサイズは変わらないため、別のサイズを求めると終了コード1で今のサイズを伝えます。変えるにはサンドボックスを停止して起動し直してください。画面が大きいほどゲストのメモリとライブビューの帯域を多く使います。1920x1080でChromiumを開くなら2048 MiBで足ります。

## 見るだけのリンクを共有する

`kumoba desktop`は`watchUrl`も表示します。同じデスクトップを、キーボード、マウス、クリップボードなしで開くリンクです。操作には加わらず様子だけ見てほしい人に渡します。ビューアページには「Watching only」と表示され、**Copy from desktop** ボタンは表示されません。有効期限は`url`と同じです。

```sh
kumoba desktop "$id" --user kumoba --json | jq -r .watchUrl
```

リンクやページを書き換えても操作はできません。アクセスの種類はリンクに署名されていて、kumobadが見るために開いたストリームの入力はエンジン自体が無視します。リンクがnoVNCを開くときは、noVNCに見るだけのモードがないため`watchUrl`はありません。kumoba 0.7.1以前のイメージでも、デスクトップヘルパーがそのためにエンジンを起動しないのでありません。コードからは`sandbox.desktop.liveView({ watchOnly: true })`でこのリンクを取得できます。リンクがないときは、操作できるリンクを返す代わりにエラーを投げます。

## noVNCのビューアを使う

kumoba 0.4以前のイメージにはこのビューアが入っていないため、`kumoba desktop`はnoVNCを開きます。新しいイメージでnoVNCを使うには、次のように指定します:

```sh
kumoba desktop "$id" --user kumoba --viewer vnc --open
```

出力の`viewer`フィールドで、リンクがどちらを開くかがわかります。`stream`または`vnc`です。

## リモートマシンのライブビューを開く

kumobadがサーバーで動いている場合は、手元のPCからプレビュー用のポートを転送します:

```sh
ssh -N -L 7789:127.0.0.1:7789 my-server &
```

サーバーで`kumoba desktop <id> --user kumoba`を実行し、表示された`url`を手元のブラウザで開きます。

## エージェントにデスクトップを操作させる

Claude CodeやCodexのようにシェルを使えるコーディングエージェントは、`kumoba` CLIだけでデスクトップを見て操作できます。`screenshot`と`ui-tree`で画面を見て、`click`、`type`、`key`などの入力コマンドで操作します。どれも1回のシェルコマンドです。

1. `default`イメージからサンドボックスを作って起動し、IDを省いたコマンドがこのサンドボックスを使うように設定します:

   ```sh
   export KUMOBA_SANDBOX=$(kumoba create --image default --start -q)
   ```

2. デスクトップを起動し、エージェントの作業を見るためにブラウザで開きます:

   ```sh
   kumoba desktop --user kumoba --open
   ```

   このコマンドはデスクトップが最初の画面を描画してから戻るので、エージェントの最初のスクリーンショットにはデスクトップが写ります。20秒たっても描画されないときは、`"painted": false`と`warning`を付けて戻ります。

3. 次の指示をエージェントに渡します。たとえば`CLAUDE.md`や`AGENTS.md`に書きます:

   ```md
   ## Sandbox desktop

   You can see and use a Linux desktop (1024x768) with the `kumoba` CLI.
   KUMOBA_SANDBOX is set, so leave the sandbox id out of these commands.

   - Look: `kumoba screenshot --settle` saves a PNG and prints its path and size.
     Open the file to see the screen. Look before you act, and again after.
   - Find targets: `kumoba ui-tree` lists visible buttons, fields and windows as
     `role "name" at X,Y`. Click those points rather than guessing from the image.
   - Click: `kumoba click X Y`, with `--button right` or `--double` when needed.
     `kumoba hover X Y` moves the pointer without clicking.
   - Type: click the field first, then `kumoba type "text"`. Write text that
     starts with `-`, or looks like `name=value`, as `--text=...`, and a
     leading `@` as `@@`.
   - Keys: `kumoba key Return`, or a combination such as `kumoba key ctrl+l`.
   - Scroll and drag: `kumoba scroll X Y down --amount 5`, `kumoba drag X1 Y1 X2 Y2`.
   - Web pages: `kumoba exec --user kumoba -- kumoba-browse https://example.com`
     opens Chromium on a page, and `ui-tree` then lists its address bar, buttons
     and the page's links.
   - Shell work: `kumoba exec -- <command>` runs a command in the sandbox, which
     is faster than typing it into a terminal.
   - When a command fails, run the command its `hint:` line names.
   ```

`KUMOBA_SANDBOX`を設定しない場合は、`kumoba click "$id" 300 200`のように、各コマンドの最初にサンドボックスIDを渡します。

[kumobaのエージェントスキル](/ja/guide/coding-agents)は、スキルを読めるエージェントに、これらのコマンドとCLIのほかの使い方を教えます。

| コマンド | 例 | 動作 |
| --- | --- | --- |
| `screenshot` | `kumoba screenshot --settle` | 画面のPNGを`~/.kumoba/screenshots`に保存し、パスとサイズを表示します。`--settle`は画面の変化が止まるまで最大3秒待ち、全体が1色の画面では止まりません。`-o FILE`で保存先を指定でき、`--format jpeg`(`--quality 1`から`100`)を付けると大きな画面や情報の多い画面をずっと小さなJPEGで保存します。`--json`は`{"path", "format", "width", "height", "bytes"}`を表示します |
| `ui-tree` | `kumoba ui-tree` | 画面に見えている名前付きの要素を1行に1つ表示します: `push button "Send" at 812,440`。`--limit`と`--max-depth`で範囲を絞れ、`--json`は各要素の矩形も表示します |
| `click` | `kumoba click 812 440` | 指定した位置をクリックします。`--button right`または`middle`、ダブルクリックは`--double`です |
| `hover` | `kumoba hover 812 440` | クリックせずにポインタを移動します |
| `drag` | `kumoba drag 100 200 400 200` | 1つ目の位置でボタンを押し、2つ目の位置まで動かして離します |
| `scroll` | `kumoba scroll 500 400 down --amount 5` | 指定した位置でホイールを`up`または`down`に回します。`--amount`を省くと3段です |
| `type` | `kumoba type "hello world"` | フォーカスのある欄に文字を入力します。改行はReturnキーになります |
| `key` | `kumoba key ctrl+shift+t` | `Return`、`Tab`、`Escape`、`F5`などのキー、または`+`でつないだ組み合わせを押します。`Enter`、`ArrowLeft`、`PageUp`などのキー名は大文字と小文字を区別せず、修飾キーと組み合わせた英字も大文字と小文字を区別しないので、`ctrl+A`は`ctrl+a`と同じです |

これらのコマンドはデスクトップを起動したユーザーとして動くので、画面、入力、アクセシビリティツリーはすべて同じセッションのものです。`kumoba desktop`の前に実行すると、それを実行するようにというヒント付きで終了ステータス1で終わります。Linuxのサンドボックスで動き、macOSのサンドボックスにはライブビューだけがあります。同じコマンドは[HTTP API(英語)](/http-api#screenshots-and-input)のルートとしても使えます。

## 入力前に画面を確認する

`screenshot --json`または`ui-tree --json`が返す最新の`stateId`を、入力コマンドの`--state-id`に指定できます。トークンは30秒間、1回のリクエストに限り有効です。`stale_state`が返ったら、画面を確認し直してください。`KUMOBA_SANDBOX`を設定してデスクトップを起動し、jqをインストールしてから実行します。

```sh
state=$(kumoba screenshot --settle --json | jq -er .stateId)
kumoba actions '[{"kind":"key","key":"Tab"},{"kind":"key","key":"Return"}]' --state-id "$state"
```

`actions`は最大32件の操作を順番に実行し、最初の失敗で停止します。`executed`と`total`を比較してください。MCPでは`actions`と一緒に`stateId`を渡します。TypeScriptでは`desktop.uiTree()`または`desktop.screenshotWithState()`で取得した`stateId`を`desktop.actions(inputs, { stateId })`に渡します。

## Chromiumを要素ごとに操作する

更新後の`kumoba-browse`は専用のプロファイルでChromiumを起動します。普段のCookieやログイン状態が引き継がれない場合があります。デバッグ用の`127.0.0.1:9222`はゲスト内だけで使い、プレビューリンクで公開しないでください。

最新の`default`イメージで、環境変数`KUMOBA_SANDBOX`にサンドボックスIDを設定します。デスクトップを起動し、`kumoba-browse`でChromiumを開きます。デバッグポートは公開しないでください。

```sh
kumoba desktop --user kumoba
kumoba exec --user kumoba -- kumoba-browse https://example.com
kumoba browser tabs
kumoba browser snapshot
kumoba browser click 1
```

`browser open`で新しいタブを開き、`browser navigate`で読み込みを待ちます。`browser activate`と`browser close`にはタブIDを渡します。`--tab-id ID`で操作対象を指定できます。入力には`kumoba browser type 2 hello --clear`や`kumoba browser type --selector '#q' --text hello`を使います。ページが変わったら再度`snapshot`を実行してください。TypeScriptでは`sandbox.browser`、MCPでは`browser-snapshot`などのツールを使います。
