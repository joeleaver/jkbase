"use strict";
// The profile is for the address shown. The password isn't sent: the device asks for it.
document.getElementById("profile").addEventListener("submit", (event) => {
  event.target.elements.address.value = document.getElementById("address").textContent;
});
