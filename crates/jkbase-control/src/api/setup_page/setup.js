"use strict";
// The link's secret is after the "#", which the browser sends to nobody. It goes out in the body of
// one request, and only when the button is pressed.
const at = (id) => document.getElementById(id);
const parts = location.hash.slice(1).split(".");
// Out of the address bar and this tab's history.
history.replaceState(null, "", location.pathname);

const say = (text) => {
  at("said").textContent = text;
};

if (parts.length !== 3 || parts.some((p) => !p)) {
  at("take").disabled = true;
  say("This link isn't complete. Open it as it was sent to you.");
}

at("take").addEventListener("click", async () => {
  at("take").disabled = true;
  say("One moment…");
  const [plane, mailbox, secret] = parts;
  let answer;
  let response;
  try {
    response = await fetch("/mail/setup", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ plane, mailbox, secret }),
      credentials: "omit",
      referrerPolicy: "no-referrer",
    });
    answer = await response.json();
  } catch {
    say("The answer didn't arrive. Try again; if the link was used up, ask for a new one.");
    at("take").disabled = false;
    return;
  }
  if (!response.ok) {
    say(answer.error || "That didn't work.");
    // A link that is used up stays so.
    at("take").disabled = response.status === 404;
    return;
  }
  at("address").textContent = answer.address;
  at("password").textContent = answer.password;
  for (const name of ["imap", "smtp", "smtp_starttls"]) {
    const server = answer.settings[name];
    const how = server.security === "tls" ? "SSL/TLS" : "STARTTLS";
    at(name).textContent = `${server.host}, port ${server.port}, ${how}`;
  }
  at("before").hidden = true;
  at("after").hidden = false;
  say("");
});
