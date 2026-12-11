const assert = require('node:assert/strict');
const {randomBytes} = require('node:crypto');
const {readFile} = require('node:fs/promises');
const path = require('node:path');
const {test} = require('node:test');

const enabled = process.env.MM_TEST_COMPOSER === '1';
const enhancement = path.join(__dirname, '../enhancements/composer.js');

async function eventually(read, expected) {
    const deadline = Date.now() + 10000;
    let actual;
    do {
        actual = await read();
        if (actual === expected) return;
        await new Promise((resolve) => setTimeout(resolve, 100));
    } while (Date.now() < deadline);
    assert.equal(actual, expected);
}

const keyboardModifier = process.platform === 'darwin' ? 'Meta' : 'Control';
const focusId = (page) => page.evaluate(() => document.activeElement.id);
const selection = (editor) => editor.evaluate((field) => [field.selectionStart, field.selectionEnd, field.selectionDirection]);
const select = (editor, start, end, direction = 'forward') =>
    editor.evaluate((field, range) => field.setSelectionRange(...range), [start, end, direction]);

async function paste(page, text) {
    await page.evaluate((value) => navigator.clipboard.writeText(value), text);
    await page.keyboard.press(keyboardModifier + '+v');
}

async function openThread(page, root) {
    await page.getByText(root.message, {exact: true}).first().hover();
    await page.locator(`[id="CENTER_commentIcon_${root.id}"]`).click();
    await page.locator('#reply_textbox').waitFor();
}

test('Mattermost web preserves paste and toggles live channel and thread editors', {skip: !enabled, timeout: 90000}, async () => {
    const {chromium} = require('playwright');
    const env = process.env;
    const url = new URL(env.MM_TEST_URL);
    assert.equal(url.protocol, 'http:');
    assert.equal(url.hostname, '127.0.0.1', 'Use a disposable loopback fixture.');
    const origin = url.origin;

    async function api(user, endpoint, method = 'GET', body) {
        const result = await fetch(origin + '/api/v4' + endpoint, {
            method,
            headers: {'Authorization': 'Bearer ' + env['MM_TEST_TOKEN_' + user], 'Content-Type': 'application/json'},
            body: body && JSON.stringify(body),
            signal: AbortSignal.timeout(10000),
        });
        assert.ok(result.ok, `Fixture API returned ${result.status} for ${method} ${endpoint.replace(/[a-z0-9]{26}/g, '<id>')}`);
        return result.json();
    }

    const team = await api('A', '/teams/' + env.MM_TEST_TEAM);
    const channel = await api('A', '/channels', 'POST', {
        team_id: team.id,
        name: 'composer-check-' + randomBytes(6).toString('hex'),
        display_name: 'Composer checks',
        type: 'O',
    });
    let browser;
    try {
        await api('A', `/channels/${channel.id}/members`, 'POST', {user_id: env.MM_TEST_USER_ID_B});
        const root = await api('A', '/posts', 'POST', {
            channel_id: channel.id, message: 'Synthetic composer test thread',
        });
        browser = await chromium.launch({
            channel: 'chrome',
            args: ['--disable-background-networking', '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],
        });

        async function open(user, enhanced) {
            const context = await browser.newContext({viewport: {width: 1440, height: 1000}});
            await context.grantPermissions(['clipboard-read', 'clipboard-write'], {origin});
            await context.addCookies([
                {name: 'MMAUTHTOKEN', value: env['MM_TEST_TOKEN_' + user], url: origin, httpOnly: true},
                {name: 'MMUSERID', value: env['MM_TEST_USER_ID_' + user], url: origin},
            ]);
            if (enhanced) {
                const script = await readFile(enhancement, 'utf8');
                await context.addInitScript({
                    content: `(() => { if (window.top !== window || location.origin !== ${JSON.stringify(origin)}) return;\n${script}\n})();`,
                });
            }
            const page = await context.newPage();
            await page.goto(`${origin}/${team.name}/channels/${channel.name}`);
            const browserLink = page.getByRole('link', {name: 'View in Browser'});
            await page.locator('#post_textbox').or(browserLink).first().waitFor();
            if (await browserLink.isVisible()) await browserLink.click();
            await page.locator('#post_textbox').waitFor();
            const overlay = page.locator('[data-cy="onboarding-task-list-overlay"]');
            if (await overlay.isVisible()) await overlay.click();
            await openThread(page, root);
            return page;
        }

        async function verifyUpstreamPaste(page, editor) {
            await editor.fill('Before **selected text** after');
            await select(editor, 7, 24);
            await paste(page, 'https://example.test/path?q=yes');
            await eventually(() => editor.inputValue(), 'Before [**selected text**](https://example.test/path?q=yes) after');
            await page.keyboard.press(keyboardModifier + '+z');
            await eventually(() => editor.inputValue(), 'Before **selected text** after');
            await select(editor, 7, 24);
            await paste(page, 'plain text');
            await eventually(() => editor.inputValue(), 'Before plain text after');
            await select(editor, 0, 0);
            await paste(page, 'https://example.test ');
            await eventually(() => editor.inputValue(), 'https://example.test Before plain text after');
        }

        const baseline = await open('A', false);
        for (const id of ['post_textbox', 'reply_textbox']) {
            const editor = baseline.locator('#' + id);
            await editor.focus();
            await baseline.keyboard.press('F8');
            assert.equal(await focusId(baseline), id);
            await verifyUpstreamPaste(baseline, editor);
        }
        console.log('Baseline: web link paste with one undo works in both composers; F8 keeps the current focus.');

        const page = await open('B', true);
        const post = page.locator('#post_textbox');
        const reply = page.locator('#reply_textbox');
        const focusReply = page.getByRole('button', {name: 'Focus thread reply'});
        const focusChannel = page.getByRole('button', {name: 'Focus channel message'});
        await focusReply.waitFor();
        await focusChannel.waitFor();
        assert.match(await focusReply.ariaSnapshot(), /button "Focus thread reply"/);
        assert.match(await focusChannel.ariaSnapshot(), /button "Focus channel message"/);
        assert.equal(await focusReply.getAttribute('aria-keyshortcuts'), 'F8');
        assert.equal(await focusChannel.getAttribute('aria-controls'), 'post_textbox');

        for (const editor of [post, reply]) await verifyUpstreamPaste(page, editor);
        await post.fill('Channel draft stays separate');
        await reply.fill('Thread reply delivered to the other account');
        await select(reply, 7, 12, 'backward');
        await post.focus();
        await select(post, 3, 3);
        await page.keyboard.press('F8');
        assert.equal(await focusId(page), 'reply_textbox');
        assert.deepEqual(await selection(reply), [7, 12, 'backward']);
        await page.keyboard.press('F8');
        assert.equal(await focusId(page), 'post_textbox');
        assert.deepEqual((await selection(post)).slice(0, 2), [3, 3]);

        await post.dispatchEvent('compositionstart');
        await page.keyboard.press('F8');
        assert.equal(await focusId(page), 'post_textbox');
        await post.dispatchEvent('compositionend');
        await focusReply.focus();
        await page.keyboard.press('Space');
        assert.equal(await focusId(page), 'reply_textbox');
        assert.deepEqual(await selection(reply), [7, 12, 'backward']);
        await focusChannel.click();
        assert.equal(await focusId(page), 'post_textbox');
        assert.deepEqual((await selection(post)).slice(0, 2), [3, 3]);
        assert.equal(await post.inputValue(), 'Channel draft stays separate');
        assert.equal(await reply.inputValue(), 'Thread reply delivered to the other account');
        console.log('Enhanced: both buttons expose accessible names; F8 and button activation preserve caret and selection; IME ignores F8.');

        const composer = page.locator('.AdvancedTextEditor__cell').filter({has: reply});
        const sent = page.waitForResponse((response) =>
            new URL(response.url()).pathname === '/api/v4/posts' && response.request().method() === 'POST');
        await composer.getByRole('button', {name: 'Send Now'}).click();
        const result = await sent;
        assert.ok(result.ok(), 'Thread reply was accepted by the fixture.');
        const posted = await api('A', '/posts/' + (await result.json()).id);
        assert.equal(posted.root_id, root.id);
        assert.equal(posted.message, 'Thread reply delivered to the other account');
        await baseline.getByText(posted.message, {exact: true}).first().waitFor();
        assert.equal(await post.inputValue(), 'Channel draft stays separate');
        console.log('Send: the other account sees the reply in the original thread and the channel draft is intact.');

        await page.locator('.sidebar--right__close').click();
        await reply.waitFor({state: 'detached'});
        await focusReply.waitFor({state: 'detached'});
        await post.focus();
        await page.keyboard.press('F8');
        assert.equal(await focusId(page), 'post_textbox');
        await openThread(page, root);
        await focusReply.waitFor();
        await focusChannel.waitFor();
        assert.equal(await page.locator('[data-mm-desktop-composer-focus]').count(), 2);
        assert.equal(await post.inputValue(), 'Channel draft stays separate');
        console.log('Lifecycle: closing the thread removes both controls, reopening restores one per editor.');

        // Stand-ins exercise fail-closed behavior without changing the fixture's editor settings.
        const unsupported = await page.context().newPage();
        await unsupported.goto(origin + '/api/v4/system/ping');
        await unsupported.setContent(`
            <div class="AdvancedTextEditor__cell"><textarea id="post_textbox"></textarea><div class="splitSendButton"></div></div>
            <div class="AdvancedTextEditor__cell"><div id="reply_textbox" contenteditable></div><div class="splitSendButton"></div></div>
        `);
        await unsupported.addScriptTag({path: enhancement});
        await unsupported.locator('#post_textbox').focus();
        await unsupported.keyboard.press('F8');
        assert.equal(await focusId(unsupported), 'post_textbox');
        assert.equal(await unsupported.locator('[data-mm-desktop-composer-focus]').count(), 0);
        console.log('Unsupported: a contenteditable peer receives no button and F8 leaves focus unchanged.');
    } finally {
        if (browser) await browser.close();
        await api('A', '/channels/' + channel.id, 'DELETE');
    }
});
