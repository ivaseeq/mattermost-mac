"use strict";

const form = document.querySelector("#workspace-form");
const addressInput = document.querySelector("#server-address");
const providerInput = document.querySelector("#identity-providers");
const submitButton = form.querySelector("button");
const statusLine = document.querySelector("#status");
let editedAddress = false;
let editedProviders = false;
let providerLookup;

addressInput.addEventListener("input", () => {
  editedAddress = true;
  editedProviders = false;
  providerLookup = undefined;
  providerInput.value = "";
});
providerInput.addEventListener("input", () => { editedProviders = true; });

function restoreProviders() {
  const address = addressInput.value.trim();
  if (!address || editedProviders) return Promise.resolve();
  if (providerLookup?.address === address) return providerLookup.promise;

  const lookup = { address };
  providerLookup = lookup;
  lookup.promise = window.__TAURI__.core.invoke("remembered_identity_providers", { address })
    .then((providers) => {
      if (providerLookup === lookup && !editedProviders && Array.isArray(providers)) {
        providerInput.value = providers.join("\n");
      }
    })
    .catch((error) => {
      if (providerLookup === lookup) providerLookup = undefined;
      throw error;
    });
  return lookup.promise;
}

addressInput.addEventListener("change", () => { void restoreProviders().catch(() => {}); });

async function restoreAddress() {
  try {
    const saved = await window.__TAURI__.core.invoke("remembered_workspace");
    if (typeof saved === "string" && !editedAddress && !addressInput.value) {
      addressInput.value = saved;
      await restoreProviders();
    }
  } catch {
    // Submission retries the lookup and can show the native error.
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
  addressInput.readOnly = true;
  providerInput.readOnly = true;
  statusLine.textContent = "";
  try {
    await restoreProviders();
    const identityProviders = providerInput.value.split(/\n/).map((line) => line.trim()).filter(Boolean);
    await window.__TAURI__.core.invoke("open_workspace", { address, identityProviders });
  } catch (error) {
    statusLine.textContent = typeof error === "string" ? error : launcherText.failed;
    addressInput.focus();
  } finally {
    addressInput.readOnly = false;
    providerInput.readOnly = false;
    submitButton.disabled = false;
    submitButton.textContent = launcherText.open;
  }
});

void restoreAddress();
