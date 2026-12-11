// This enhancement runs in the authenticated Mattermost webview. The shell
// decides which origin can receive it. It only adjusts the presentation layer.
(() => {
    'use strict';

    if (window !== window.top) {
        return;
    }

    const channelSelector = '#postListScrollContainer.post-list__dynamic';
    const threadSelector = '#threadViewerScrollContainer.post-list__dynamic--RHS';
    const rowSelector = '.post[id^="post_"], .post[id^="rhsPost_"]';
    const styleId = 'mmac-reading-style';
    const activeAttribute = 'data-mmac-reading';
    const preferenceKey = 'mmac.reading';

    function start() {
        if (document.getElementById(styleId) || !document.body) {
            return;
        }

        const style = document.createElement('style');
        style.id = styleId;
        style.textContent = `
            html[${activeAttribute}] ${channelSelector} > .innerList,
            html[${activeAttribute}] ${threadSelector} > .innerList {
                max-inline-size: 76ch;
                margin-inline: auto;
            }

            #mmac-reading-toggle {
                color: var(--center-channel-color, currentColor);
                display: inline-grid;
                place-items: center;
                flex: 0 0 auto;
                min-inline-size: 28px;
                min-block-size: 26px;
                padding: 0;
                border: 1px solid transparent;
                border-radius: 4px;
            }

            #mmac-reading-toggle[aria-pressed="true"] {
                background: rgba(var(--button-bg-rgb, 28, 88, 217), 0.12);
                color: var(--button-bg, currentColor);
                border-color: currentColor;
            }

            #mmac-reading-toggle:focus-visible {
                outline: 2px solid var(--button-bg, currentColor);
                outline-offset: 1px;
            }

            #mmac-reading-toggle.navbar-toggle {
                min-inline-size: 36px;
                min-block-size: 34px;
                margin-inline: 2px;
            }

            #mmac-reading-toggle::before {
                content: "";
                inline-size: 14px;
                block-size: 16px;
                border: 1.5px solid currentColor;
                border-radius: 2px;
                background-image: linear-gradient(currentColor, currentColor),
                    linear-gradient(currentColor, currentColor),
                    linear-gradient(currentColor, currentColor);
                background-repeat: no-repeat;
                background-position: center 3px, center 6px, center 9px;
                background-size: 8px 1px, 8px 1px, 5px 1px;
            }

            @media (prefers-reduced-motion: reduce) {
                #mmac-reading-toggle { transition: none; }
            }
        `;
        document.head.append(style);
        if (!style.sheet) {
            style.remove();
            return;
        }

        const button = document.createElement('button');
        button.id = 'mmac-reading-toggle';
        button.type = 'button';
        let enabled = readPreference();
        let layoutFrame = 0;
        let restoreController;

        function viewports() {
            return [channelSelector, threadSelector]
                .map(selector => document.querySelector(selector))
                .filter(viewport => viewport?.firstElementChild?.classList.contains('innerList'));
        }

        function updateControls() {
            layoutFrame = 0;
            const view = viewports();
            const hasChannel = view.some(viewport => viewport.id === 'postListScrollContainer');
            const desktop = document.querySelector('#channel-header[data-channelid] .channel-header__icons');
            const thread = view.find(viewport => viewport.id === 'threadViewerScrollContainer');
            const threadControls = thread?.closest('#sidebar-right.is-open')
                ?.querySelector('#rhsContainer > .sidebar--right__header > .controls');
            const mobile = document.querySelector('.navbar-header > .navbar-info-button')?.parentElement;

            let target;
            if (hasChannel && desktop?.getClientRects().length) {
                target = desktop;
            } else if (threadControls?.getClientRects().length) {
                target = threadControls;
            } else if (hasChannel && mobile?.getClientRects().length) {
                target = mobile;
            }

            if (!target) {
                button.remove();
                document.documentElement.removeAttribute(activeAttribute);
                return;
            }

            const locale = document.documentElement.lang || navigator.language;
            const label = /^ru(?:-|$)/i.test(locale) ? 'Режим чтения' : 'Reading mode';
            button.title = label;
            button.setAttribute('aria-label', label);
            button.setAttribute('aria-pressed', String(enabled));

            if (button.parentElement !== target) {
                const focused = document.activeElement === button;
                button.className = target === mobile
                    ? 'navbar-toggle navbar-right__icon pull-right'
                    : 'btn btn-icon btn-xs';
                const close = target === threadControls ? target.querySelector('#rhsCloseButton') : null;
                target.insertBefore(button, close);
                if (focused) {
                    button.focus({preventScroll: true});
                }
            }
            document.documentElement.toggleAttribute(activeAttribute, enabled);
        }

        function queueControlsUpdate() {
            if (!layoutFrame) {
                layoutFrame = requestAnimationFrame(updateControls);
            }
        }

        // Leave the insertion point in the active composer alone on pointer activation.
        // Tab, Space and Enter retain the semantics of a native button.
        button.addEventListener('pointerdown', event => {
            if (event.isPrimary && event.button === 0 &&
                document.activeElement?.matches('textarea, [contenteditable="true"]')) {
                event.preventDefault();
            }
        });

        button.addEventListener('click', () => {
            restoreController?.abort();
            const anchors = viewports().map(captureAnchor);
            const path = location.pathname;

            enabled = !enabled;
            savePreference(enabled);
            updateControls();

            restoreController = new AbortController();
            restoreAnchors(anchors, path, restoreController);
        });

        const observer = new MutationObserver(records => {
            // Mattermost replaces measured rows within .innerList while scrolling.
            // The toggle only depends on the surrounding workspace topology.
            if (records.some(({target}) => !target.closest?.('.innerList'))) {
                queueControlsUpdate();
            }
        });
        observer.observe(document.documentElement, {
            subtree: true,
            childList: true,
            attributes: true,
            attributeFilter: ['lang'],
        });
        window.addEventListener('resize', queueControlsUpdate, {passive: true});
        updateControls();
    }

    function readPreference() {
        try {
            return localStorage.getItem(preferenceKey) === '1';
        } catch {
            return false;
        }
    }

    function savePreference(enabled) {
        try {
            localStorage.setItem(preferenceKey, enabled ? '1' : '0');
        } catch {
            // The current document can still use the toggle with storage disabled.
        }
    }

    function captureAnchor(viewport) {
        const bounds = viewport.getBoundingClientRect();
        const latest = viewport.scrollHeight - viewport.clientHeight - viewport.scrollTop <= 2;
        const positions = [];
        if (!latest) {
            for (const post of viewport.querySelectorAll(rowSelector)) {
                const rect = post.getBoundingClientRect();
                if (rect.bottom > bounds.top && rect.top < bounds.bottom) {
                    positions.push({id: post.id, offset: rect.top - bounds.top});
                    if (positions.length === 4) {
                        break;
                    }
                }
            }
        }
        return {viewport, latest, positions};
    }

    function restoreAnchors(anchors, path, controller) {
        const {signal} = controller;
        for (const type of ['pointerdown', 'wheel', 'keydown']) {
            window.addEventListener(type, () => controller.abort(), {signal, capture: true, passive: true});
        }

        // The virtual list measures newly wrapped rows on subsequent frames.
        // A bounded correction keeps the position without following the user.
        let remainingFrames = 8;
        function restore() {
            if (signal.aborted || location.pathname !== path) {
                controller.abort();
                return;
            }

            for (const {viewport, latest, positions} of anchors) {
                if (!viewport.isConnected || !viewport.clientHeight) {
                    continue;
                }
                if (latest) {
                    const end = viewport.scrollHeight - viewport.clientHeight;
                    if (Math.abs(end - viewport.scrollTop) >= 1) {
                        viewport.scrollTop = end;
                    }
                    continue;
                }

                for (const {id, offset} of positions) {
                    const post = document.getElementById(id);
                    if (!post || !viewport.contains(post)) {
                        continue;
                    }

                    const rect = post.getBoundingClientRect();
                    const top = viewport.getBoundingClientRect().top;
                    // If a partially visible post has become shorter, keep its end visible.
                    const desired = Math.max(offset, 1 - rect.height);
                    const adjustment = rect.top - top - desired;
                    if (Math.abs(adjustment) >= 1) {
                        viewport.scrollTop += adjustment;
                    }
                    break;
                }
            }

            if (--remainingFrames > 0) {
                requestAnimationFrame(restore);
            } else {
                controller.abort();
            }
        }
        requestAnimationFrame(restore);
    }

    if (document.readyState === 'loading') {
        document.addEventListener('DOMContentLoaded', start, {once: true});
    } else {
        start();
    }
})();
