import { verifyToken } from "./api.js";
import { startDbBackupPollLoop } from "./db-api.js";
import { startDomainPollLoop } from "./domains-api.js";
import { startLogTailLoop } from "./logs.js";
import { render } from "./render.js";
import { state } from "./state.js";

// --- Init ---

startLogTailLoop();
startDomainPollLoop();
startDbBackupPollLoop();

if (state.token) {
  state.view = "loading";
  render();
  verifyToken();
} else {
  state.view = "auth";
  render();
}
