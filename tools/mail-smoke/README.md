# mail-smoke

The test app for turning managed mail on, and for checking it afterwards
([docs/mail-activation-runbook.md](../../docs/mail-activation-runbook.md), steps 7 to 9). It runs as the project
`mail-smoke` on `mailtest.joeleaver.com`.

- **Inbound:** mail to `smoke@` is POSTed to `/_jkbase/mail`. The log says `inbound: sig ok` and the SPF, DKIM
  and DMARC results.
- **Outbound:** `POST /smtp-test?to=simulator|self|inbox` sends one message through `172.16.0.1:587` and answers
  the server's reply. It needs the `SMOKE_TOKEN` secret in the `X-Smoke-Token` header; anyone else gets 404.
  `self` mails its own address (the whole circle: SES out, our MX in). `inbox` is the address in the secret `SMOKE_TO`.
