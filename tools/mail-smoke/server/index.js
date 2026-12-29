// The mail smoke app: takes signed inbound mail, and sends through the host's submission port.
// It logs whether the signature held and what the MX found (SPF, DKIM, DMARC), never a body.
import nodemailer from "nodemailer";
import { createHash, createHmac, timingSafeEqual } from "node:crypto";

const { JKBASE_MAIL_SIGNING_SECRET: SIGNING_SECRET, SMOKE_TOKEN } = process.env;
const FROM = "smoke@mailtest.joeleaver.com";
// Where /smtp-test may send. A real inbox comes from the SMOKE_TO secret, so no address is in git.
const TARGETS = {
  simulator: "success@simulator.amazonses.com",
  self: FROM,
  inbox: process.env.SMOKE_TO,
};

const same = (a, b) => a.length === b.length && timingSafeEqual(a, b);
const digest = (s) => createHash("sha256").update(s).digest();

// jkbase-common/src/mail_inbound.rs `canonical`: the header values as sent, one per line.
function signatureOk(h, body) {
  const ts = h.get("jkbase-mail-timestamp") ?? "";
  if (!SIGNING_SECRET || !/^\d+$/.test(ts) || Math.abs(Date.now() / 1000 - Number(ts)) > 300) return false;
  const signed = ["jkbase-mail-v1", h.get("jkbase-mail-id"), ts, h.get("jkbase-mail-from"),
    h.get("jkbase-mail-to"), h.get("jkbase-mail-auth"), h.get("jkbase-mail-remote-ip"),
    createHash("sha256").update(body).digest("hex")].join("\n");
  const want = "v1=" + createHmac("sha256", SIGNING_SECRET).update(signed).digest("hex");
  return same(Buffer.from(h.get("jkbase-signature") ?? ""), Buffer.from(want));
}

// The host's submission port: no TLS and no password, the VM's address says who sends.
const smtp = nodemailer.createTransport({ host: "172.16.0.1", port: 587, secure: false, ignoreTLS: true });

const text = (body, status = 200) => new Response(body + "\n", { status });

Bun.serve({
  port: Number(process.env.PORT ?? 8080),
  async fetch(req) {
    const url = new URL(req.url);
    if (url.pathname === "/health") return text("ok");
    if (req.method === "POST" && url.pathname === "/_jkbase/mail") {
      const body = Buffer.from(await req.arrayBuffer());
      if (!signatureOk(req.headers, body)) {
        console.log("inbound: sig BAD");
        return text("bad signature", 401);
      }
      console.log("inbound: sig ok", req.headers.get("jkbase-mail-to"), req.headers.get("jkbase-mail-auth"));
      return text("ok");
    }
    if (req.method === "POST" && url.pathname === "/smtp-test") {
      const given = req.headers.get("x-smoke-token") ?? "";
      if (!SMOKE_TOKEN || !same(digest(given), digest(SMOKE_TOKEN))) return text("not found", 404);
      const to = TARGETS[url.searchParams.get("to") ?? "simulator"];
      if (!to) return text("no such target", 400);
      try {
        const sent = await smtp.sendMail({ from: FROM, to, subject: "jkbase mail smoke test", text: "hello" });
        console.log("smtp-test:", sent.response);
        return text(sent.response);
      } catch (e) {
        console.log("smtp-test failed:", e.message);
        return text(e.message, 502);
      }
    }
    return text("not found", 404);
  },
});
