"use strict";

const launcherText = (() => {
  const language = navigator.language.split("-")[0].toLowerCase();
  const english = {
    empty: "Enter your workspace address.",
    opening: "Opening…",
    failed: "Couldn’t open the workspace. Check the address and try again.",
    open: "Open workspace",
  };
  if (language !== "ru") return english;

  document.documentElement.lang = "ru";
  document.title = "Открыть рабочее пространство";
  document.querySelector("h1").textContent = "Открыть рабочее пространство";
  document.querySelector(".intro").textContent = "Введите адрес, по которому вы входите в Mattermost.";
  document.querySelector('label[for="server-address"]').textContent = "Адрес сервера";
  document.querySelector("#sso-summary").textContent = "Корпоративный вход (SSO)";
  document.querySelector('label[for="identity-providers"]').textContent = "Доверенные провайдеры входа";
  document.querySelector("#sso-hint").textContent = "Если сервер перенаправляет на отдельный сайт для входа, укажите его HTTPS-адрес без пути. По одному адресу на строку.";
  document.querySelector('button[type="submit"]').textContent = "Открыть";
  return {
    empty: "Введите адрес сервера.",
    opening: "Открываем…",
    failed: "Не удалось открыть рабочее пространство. Проверьте адрес и попробуйте ещё раз.",
    open: "Открыть",
  };
})();
