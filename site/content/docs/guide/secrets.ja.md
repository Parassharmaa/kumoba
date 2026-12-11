---
title: トークンを明かさずにサンドボックスへ渡す
description: サンドボックス内のコードにAPIトークンを見せずに使わせる方法です。ゲストにはプレースホルダーを渡し、許可したホスト宛てのHTTPS通信にだけkumobadが本物の値を差し込みます。
---

シークレットを使うと、サンドボックス内のコードに認証情報を見せることなくAPIを呼び出せます。ゲストの環境変数にはプレースホルダーが入り、許可したホスト宛てのHTTPSリクエストにだけkumobadが本物の値を差し替えます。

始める前に、ネットワークモードが`open`または`allowlist`の起動済みサンドボックスIDを`$id`に入れておきます。

1. シークレットを設定します:

   ```sh
   kumoba set-secrets "$id" secrets='[{"name":"gh","value":"ghp_your_token","hosts":["api.github.com"],"envVars":["GITHUB_TOKEN"]}]'
   ```

   トークンをシェルの履歴に残さないようにするには、JSONをファイルに保存して`secrets=@secrets.json`のように渡します。

2. サンドボックス内から通常のトークンと同じように使います:

   ```sh
   kumoba exec "$id" -- sh -c 'curl -sS -H "Authorization: Bearer $GITHUB_TOKEN" https://api.github.com/user'
   ```

   ゲスト内の`$GITHUB_TOKEN`には`kmb_secret_…`のようなプレースホルダーが入ります。`api.github.com`宛てのリクエストはkumobadから本物のトークン付きで送信されます。ほかのホスト宛てのリクエストにはプレースホルダーのまま送られます。

`set-secrets`はサンドボックスのシークレット全体を置き換えます。`secrets='[]'`を指定するとすべて削除されます。`kumoba delete-secrets --names gh`は、すべてのサンドボックスから指定したシークレットを削除します。

保証される範囲と制限については[シークレットの仕組み](/secrets)を参照してください。
