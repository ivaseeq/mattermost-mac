// Embedding contract: use the shell's main-frame initialization script wrapper.
// Before running this file as script statements, the wrapper checks the approved
// origin and supplies a lexical `base` with the installation path ending in "/".
// Install on every new document. Changing the approved server needs a fresh
// wrapper. Late mounting and same-document navigation are handled here.
(function installMattermostWorkspace() {
    const protocol = window.location.protocol;
    if (window.top !== window || typeof base !== 'string' || !base.startsWith('/') || !base.endsWith('/') ||
        (protocol !== 'https:' && protocol !== 'http:') ||
        typeof window.HTMLDialogElement?.prototype.showModal !== 'function') {
        return;
    }
    const workspaceBase = base;
    const registration = Symbol.for('mattermost-mac.workspace-commands');
    if (window[registration]) {
        return;
    }
    window[registration] = true;

    // These are public controls in the webapp. Missing or disabled controls
    // are omitted, including channel-only actions while viewing Threads.
    const commands = [
        {
            selector: 'button#SidebarChannelNavigatorButton',
            en: ['Find a channel', 'switch jump browse go to'],
            ru: ['Найти канал', 'открыть перейти список'],
        },
        {
            selector: 'a#sidebarItem_threads',
            en: ['Open Threads', 'replies followed'],
            ru: ['Открыть обсуждения', 'треды ветки ответы подписки'],
        },
        {
            selector: 'button#newDirectMessageButton',
            en: ['Start a direct message', 'dm private chat people'],
            ru: ['Начать личный чат', 'личное сообщение лс написать'],
        },
        {
            selector: '#global-header #searchFormContainer',
            en: ['Search messages', 'find posts'],
            ru: ['Поиск сообщений', 'найти текст сообщения'],
        },
        {
            selector: '#RightControlsContainer button[aria-label="Saved messages"], ' +
                '#RightControlsContainer button[aria-controls="searchContainer"] > .icon-bookmark-outline',
            en: ['Open saved messages', 'saved posts bookmarks'],
            ru: ['Открыть сохранённые сообщения', 'сохраненные закладки'],
        },
        {
            selector: '#RightControlsContainer button[aria-label="Recent mentions"], ' +
                '#RightControlsContainer button[aria-controls="searchContainer"] > .icon-at',
            en: ['Open recent mentions', 'activity mentions'],
            ru: ['Открыть недавние упоминания', 'активность ответы'],
        },
        {
            selector: 'button#channelHeaderFilesButton',
            en: ['Open channel files', 'attachments uploads'],
            ru: ['Открыть файлы канала', 'вложения загрузки'],
        },
        {
            selector: 'textarea#post_textbox, #post_textbox[contenteditable="true"]',
            en: ['Focus the message composer', 'write type draft editor'],
            ru: ['Перейти к полю сообщения', 'написать черновик редактор ввод'],
            focus: true,
        },
    ];
    const copy = {
        en: {
            launcher: 'Commands', title: 'Command palette', close: 'Close command palette', search: 'Search commands',
            empty: 'No matching commands.', unavailable: 'This command is unavailable in the current view.',
        },
        ru: {
            launcher: 'Команды', title: 'Палитра команд', close: 'Закрыть палитру команд', search: 'Поиск команд',
            empty: 'Команды не найдены.', unavailable: 'Команда недоступна в этом разделе.',
        },
    };

    const host = document.createElement('mattermost-workspace-commands');
    const shadow = host.attachShadow({mode: 'open'});
    shadow.innerHTML = `
        <style>
            :host {
                display: inline-flex;
                font: 13px system-ui, sans-serif;
            }
            button, input { font: inherit; }
            button { cursor: pointer; }
            :focus-visible { outline: 2px solid var(--button-bg, #1c58d9); outline-offset: 2px; }
            #launcher {
                align-items: center;
                background: transparent;
                border: 1px solid currentColor;
                border-radius: 6px;
                color: var(--global-header-text, #fff);
                display: flex;
                gap: 7px;
                min-height: 28px;
                padding: 3px 8px;
                white-space: nowrap;
            }
            #launcher:hover { background: rgba(128, 128, 128, .2); }
            #launcher:focus-visible { outline-color: currentColor; }
            #launcher kbd { font: inherit; opacity: .85; }
            dialog {
                background: var(--center-channel-bg, #fff);
                border: 1px solid var(--center-channel-color-16, #cbd2dd);
                border-radius: 12px;
                box-shadow: 0 18px 54px rgba(0, 0, 0, .25);
                color: var(--center-channel-color, #293241);
                color-scheme: normal;
                inset: min(14vh, 124px) 0 auto;
                margin: 0 auto;
                max-height: 72vh;
                padding: 14px;
                width: min(440px, calc(100vw - 56px));
            }
            dialog::backdrop { background: rgba(22, 31, 46, .55); }
            .heading { align-items: center; display: flex; justify-content: space-between; margin-bottom: 8px; }
            h2 { font-size: 16px; font-weight: 650; margin: 0; }
            #dismiss {
                background: none;
                border: 0;
                border-radius: 4px;
                color: inherit;
                font-size: 20px;
                min-width: 28px;
            }
            input {
                background: var(--center-channel-bg, #fff);
                border: 1px solid var(--center-channel-color-32, #8992a1);
                border-radius: 6px;
                box-sizing: border-box;
                color: inherit;
                padding: 9px 10px;
                width: 100%;
            }
            #results { margin-top: 8px; max-height: 46vh; overflow: auto; }
            [role="option"] {
                background: none;
                border: 0;
                border-radius: 6px;
                color: inherit;
                display: block;
                padding: 8px 10px;
                text-align: start;
                width: 100%;
            }
            [role="option"]:hover, [aria-selected="true"] { background: var(--button-bg-12, #e8efff); }
            [role="status"]:empty { display: none; }
            [role="status"] { padding: 8px 10px; }
            @media (max-width: 900px) { #launcher kbd { display: none; } }
        </style>
        <button id="launcher" type="button" aria-haspopup="dialog" aria-keyshortcuts="Meta+Shift+P">
            <span></span> <kbd aria-hidden="true">⇧⌘P</kbd>
        </button>
        <dialog aria-labelledby="title">
            <div class="heading">
                <h2 id="title"></h2>
                <button id="dismiss" type="button">&times;</button>
            </div>
            <input id="search" type="text" role="combobox" aria-expanded="true"
                   aria-autocomplete="list" aria-controls="results"
                   autocomplete="off" autocapitalize="off" spellcheck="false" autofocus>
            <div id="results" role="listbox"></div>
            <div id="status" role="status" aria-live="polite"></div>
        </dialog>
    `;
    const launcher = shadow.getElementById('launcher');
    const dialog = shadow.querySelector('dialog');
    const input = shadow.getElementById('search');
    const results = shadow.getElementById('results');
    const status = shadow.getElementById('status');
    const dismiss = shadow.getElementById('dismiss');
    let locale;
    let openingPath = '';
    let previousFocus;
    let available = [];
    let matches = [];
    let selected = -1;
    let composing = false;

    function isVisible(element) {
        return element instanceof HTMLElement && element.getClientRects().length > 0 &&
            getComputedStyle(element).visibility === 'visible';
    }

    function controlFor(command) {
        const match = document.querySelector(command.selector);
        const target = match?.closest('button') || match;
        if (isVisible(target) && !target.matches(':disabled') &&
            !target.closest('[aria-disabled="true"], [aria-hidden="true"], [inert]')) {
            return target;
        }
    }

    function select(index, scroll = false) {
        results.children[selected]?.setAttribute('aria-selected', 'false');
        selected = index;
        const option = results.children[selected];
        if (!option) {
            input.removeAttribute('aria-activedescendant');
            return;
        }
        option.setAttribute('aria-selected', 'true');
        input.setAttribute('aria-activedescendant', option.id);
        if (scroll) {
            option.scrollIntoView({block: 'nearest'});
        }
    }

    function render(message = '') {
        const words = input.value.trim().toLowerCase().split(/\s+/);
        matches = available.filter(command => {
            const text = command[locale].join(' ').toLowerCase();
            return words.every(word => text.includes(word));
        });
        results.replaceChildren(...matches.map((command, index) => {
            const option = document.createElement('button');
            option.type = 'button';
            option.tabIndex = -1;
            option.id = 'command-' + index;
            option.setAttribute('role', 'option');
            option.setAttribute('aria-selected', 'false');
            option.textContent = command[locale][0];
            option.addEventListener('click', () => execute(command));
            return option;
        }));
        select(matches.length ? 0 : -1);
        results.scrollTop = 0;
        status.textContent = message || (matches.length ? '' : copy[locale].empty);
    }

    function open() {
        if (dialog.open || !host.isConnected || !inWorkspace() ||
            [...document.querySelectorAll('[role="dialog"], dialog[open]')].some(isVisible)) {
            return false;
        }
        previousFocus = shadow.activeElement || document.activeElement;
        openingPath = window.location.pathname;
        available = commands.filter(controlFor);
        updateLocale();
        input.value = '';
        render();
        dialog.showModal();
        input.focus();
        return true;
    }

    function close(restoreFocus = true) {
        dialog.close();
        composing = false;
        if (restoreFocus) {
            const fallback = previousFocus === document.body ? launcher : previousFocus;
            (isVisible(fallback) ? fallback : launcher).focus({preventScroll: true});
        }
        previousFocus = undefined;
    }

    function execute(command) {
        if (window.location.pathname !== openingPath) {
            close(false);
            return;
        }
        const target = controlFor(command);
        if (!target) {
            available = commands.filter(controlFor);
            render(copy[locale].unavailable);
            input.focus();
            return;
        }
        close(false);
        target.focus({preventScroll: true});
        if (!command.focus) {
            target.click();
        }
    }

    function manageMount() {
        if (dialog.open && (!host.isConnected || window.location.pathname !== openingPath)) {
            close(false);
        }
        if (!inWorkspace()) {
            host.remove();
            return;
        }
        if (!host.isConnected) {
            const anchor = document.getElementById('RightControlsContainer');
            if (anchor?.parentElement?.id === 'global-header') {
                anchor.prepend(host);
            }
        }
        if (host.isConnected) {
            updateLocale();
        }
    }

    function inWorkspace() {
        const path = window.location.pathname;
        return path === workspaceBase.slice(0, -1) || path.startsWith(workspaceBase);
    }

    function updateLocale() {
        const language = (document.documentElement.lang.trim() || navigator.language).toLowerCase().split(/[-_]/)[0];
        const next = language === 'ru' ? 'ru' : 'en';
        if (next === locale) {
            return;
        }
        locale = next;
        const strings = copy[locale];
        launcher.querySelector('span').textContent = strings.launcher;
        launcher.title = strings.title + ' (⇧⌘P)';
        shadow.getElementById('title').textContent = strings.title;
        dismiss.setAttribute('aria-label', strings.close);
        input.setAttribute('aria-label', strings.search);
        input.placeholder = strings.search;
        results.setAttribute('aria-label', strings.launcher);
        if (dialog.open) {
            render();
        }
    }

    launcher.addEventListener('click', open);
    dismiss.addEventListener('click', () => close());
    dialog.addEventListener('keydown', event => event.stopPropagation());
    dialog.addEventListener('cancel', event => {
        event.preventDefault();
        if (!composing) {
            close();
        }
    });
    input.addEventListener('input', () => { if (!composing) render(); });
    input.addEventListener('compositionstart', () => { composing = true; });
    input.addEventListener('compositionend', () => {
        composing = false;
        render();
    });
    input.addEventListener('keydown', event => {
        if (composing || event.isComposing || event.keyCode === 229) {
            return;
        }
        if (matches.length && (event.key === 'ArrowUp' || event.key === 'ArrowDown')) {
            event.preventDefault();
            const step = event.key === 'ArrowDown' ? 1 : -1;
            select((selected + step + matches.length) % matches.length, true);
        } else if (event.key === 'Enter' && matches.length) {
            event.preventDefault();
            execute(matches[selected]);
        }
    });
    window.addEventListener('keydown', event => {
        if (event.defaultPrevented || event.repeat || event.isComposing || event.keyCode === 229 ||
            !event.metaKey || !event.shiftKey || event.ctrlKey || event.altKey ||
            (event.code !== 'KeyP' && event.key.toLowerCase() !== 'p')) {
            return;
        }
        const target = event.composedPath()[0];
        if (target instanceof HTMLElement &&
            (target.isContentEditable || target.closest('input, textarea, select, [role="textbox"]'))) {
            return;
        }
        if (open()) {
            event.preventDefault();
        }
    });

    manageMount();
    window.addEventListener('pageshow', manageMount);
    // Check the mount only. Receiving or rerendering messages does not run any
    // enhancement code, and an already mounted launcher needs no DOM query.
    window.setInterval(manageMount, 750);
})();
