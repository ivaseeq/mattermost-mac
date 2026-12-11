"use strict";

const form = document.querySelector("#workspace-form");
const addressInput = document.querySelector("#server-address");
const submitButton = form.querySelector("button");
const statusLine = document.querySelector("#status");

let editedAddress = false;
addressInput.addEventListener("input", () => { editedAddress = true; });

async function restoreAddress() {
  try {
    const saved = await window.__TAURI__.core.invoke("remembered_workspace");
    if (typeof saved === "string" && !editedAddress && !addressInput.value) addressInput.value = saved;
  } catch {
    // A first launch can proceed without reading a previously saved address.
  }
}

form.addEventListener("submit", async (event) => {
  event.preventDefault();
  if (submitButton.disabled) return;

  const address = addressInput.value.trim();
  if (!address) {
    addressInput.focus();
    statusLine.textContent = launcherText.empty;
    return;
  }

  submitButton.disabled = true;
  submitButton.textContent = launcherText.opening;
  statusLine.textContent = "";
  try {
    await window.__TAURI__.core.invoke("open_workspace", { address });
  } catch (error) {
    statusLine.textContent = typeof error === "string" ? error : launcherText.failed;
    addressInput.focus();
  } finally {
    submitButton.disabled = false;
    submitButton.textContent = launcherText.open;
  }
});

void restoreAddress();
