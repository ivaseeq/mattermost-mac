// Optional workspace script. The shell scopes it to the selected top-level origin.
(() => {
    if (window.top !== window) return;

    const editorIds = ['post_textbox', 'reply_textbox'];
    const controls = [];
    const composing = new WeakSet();
    let frame = null;

    function editors() {
        const pair = [];
        for (const id of editorIds) {
            const matches = document.querySelectorAll(`#${id}`);
            if (matches.length !== 1) return null;
            const field = matches[0];
            if (!(field instanceof HTMLTextAreaElement) || field.disabled || field.readOnly ||
                !field.closest('.AdvancedTextEditor__cell') ||
                field.closest('[hidden], [inert], [aria-hidden="true"], [aria-disabled="true"]') ||
                getComputedStyle(field).visibility !== 'visible' || !field.getClientRects().length) return null;
            pair.push(field);
        }

        // Compact layouts can put the reply editor in front of the channel editor.
        const [channel, reply] = pair.map((field) => field.getBoundingClientRect());
        if (channel.right > reply.left && reply.right > channel.left &&
            channel.bottom > reply.top && reply.bottom > channel.top) return null;
        return pair;
    }

    function focusPeer(pair, index) {
        const source = pair[index];
        const next = pair[1 - index];
        if (composing.has(source) || composing.has(next)) return false;
        const {selectionStart, selectionEnd, selectionDirection} = next;
        next.focus();
        if (document.activeElement !== next) return false;
        next.setSelectionRange(selectionStart, selectionEnd, selectionDirection);
        return true;
    }

    function makeControl(index) {
        const button = document.createElement('button');
        const peer = 1 - index;
        const russian = document.documentElement.lang.toLowerCase().split('-')[0] === 'ru';
        const labels = russian ? ['Перейти к сообщению в канале', 'Перейти к ответу в треде'] :
            ['Focus channel message', 'Focus thread reply'];
        button.type = 'button';
        button.className = 'btn btn-icon';
        button.textContent = '⇄';
        button.title = labels[peer] + ' (F8)';
        button.setAttribute('aria-label', labels[peer]);
        button.setAttribute('aria-controls', editorIds[peer]);
        button.setAttribute('aria-keyshortcuts', 'F8');
        button.dataset.mmDesktopComposerFocus = editorIds[peer];
        button.addEventListener('click', () => {
            const pair = editors();
            if (pair && button.isConnected) focusPeer(pair, index);
        });
        return button;
    }

    function refreshControls() {
        frame = null;
        const sendGroups = editors()?.map((field) =>
            field.closest('.AdvancedTextEditor__cell').querySelector('.splitSendButton'));
        if (!sendGroups?.every(Boolean)) {
            for (const control of controls) control.remove();
            controls.length = 0;
            return;
        }
        sendGroups.forEach((group, index) => {
            const control = controls[index] ?? (controls[index] = makeControl(index));
            if (control.parentElement !== group.parentElement || control.nextElementSibling !== group) {
                group.before(control);
            }
        });
    }

    function scheduleRefresh() {
        if (frame === null) frame = requestAnimationFrame(refreshControls);
    }

    window.addEventListener('keydown', (event) => {
        if (event.key !== 'F8' || event.defaultPrevented || event.repeat || event.isComposing ||
            event.altKey || event.ctrlKey || event.metaKey || event.shiftKey ||
            event.target !== document.activeElement || event.target.getAttribute('aria-expanded') === 'true') return;
        const pair = editors();
        if (!pair) return;
        const index = pair.indexOf(event.target);
        const source = index < 0 ? controls.indexOf(event.target) : index;
        if (source >= 0 && focusPeer(pair, source)) event.preventDefault();
    });
    document.addEventListener('compositionstart', (event) => composing.add(event.target), true);
    document.addEventListener('compositionend', (event) => composing.delete(event.target), true);

    new MutationObserver(scheduleRefresh).observe(document, {
        subtree: true,
        childList: true,
        attributes: true,
        attributeFilter: ['disabled', 'readonly', 'hidden', 'inert', 'aria-hidden', 'aria-disabled'],
    });
    window.addEventListener('resize', scheduleRefresh);
    scheduleRefresh();
})();
