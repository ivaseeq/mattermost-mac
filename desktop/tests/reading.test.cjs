// Run with Playwright installed and the disposable Mattermost fixture loaded.
// MM_TEST_BROWSER can point to an installed Chromium or Chrome executable.
const assert = require('node:assert/strict');
const {randomUUID} = require('node:crypto');
const path = require('node:path');
const test = require('node:test');

const channelViewport = '#postListScrollContainer';
const threadViewport = '#threadViewerScrollContainer';
const readingButton = '#mmac-reading-toggle';
const sample = 'Synthetic reading history with line wrapping, saved drafts, and separate thread navigation. ';

function required(name) {
    const value = process.env[name];
    assert.ok(value, `Missing fixture variable ${name}`);
    return value;
}

async function prepareFixture(t, base) {
    async function request(route, {body, token = 'MM_TEST_TOKEN_A', method = body ? 'POST' : 'GET'} = {}) {
        const response = await fetch(new URL(`/api/v4/${route}`, base), {
            method,
            headers: {Authorization: `Bearer ${required(token)}`, 'Content-Type': 'application/json'},
            body: body && JSON.stringify(body),
            redirect: 'error',
            signal: AbortSignal.timeout(10_000),
        });
        assert.ok(response.ok, `Fixture request returned HTTP ${response.status}`);
        return response.json();
    }

    const team = await request(`teams/${required('MM_TEST_TEAM')}`);
    const name = `reading-check-${randomUUID().slice(0, 10)}`;
    const channel = await request('channels', {
        body: {team_id: team.id, name, display_name: 'Reading mode check', type: 'O'},
    });
    t.after(async () => {
        await request(`channels/${channel.id}`, {method: 'DELETE'});
    });
    await request(`channels/${channel.id}/members`, {body: {user_id: required('MM_TEST_USER_ID_B')}});

    function peerPost(message, rootId) {
        return request('posts', {
            token: 'MM_TEST_TOKEN_B',
            body: {channel_id: channel.id, root_id: rootId, message},
        });
    }

    for (let index = 0; index < 47; index++) {
        await peerPost(`Reading fixture ${index}\n\n${sample.repeat(3 + index % 5)}`);
    }
    const root = await peerPost('Reading fixture thread root');
    for (let index = 0; index < 15; index++) {
        await peerPost(`Thread fixture ${index}\n\n${sample.repeat(2 + index % 4)}`, root.id);
    }
    return {route: `/${team.name}/channels/${name}`, town: `/${team.name}/channels/town-square`, root};
}

function settle(page) {
    return page.evaluate(async () => {
        for (let frame = 0; frame < 12; frame++) {
            await new Promise(requestAnimationFrame);
        }
    });
}

function layout(viewport) {
    return viewport.evaluate((view) => {
        const bounds = view.getBoundingClientRect();
        const first = [...view.querySelectorAll('.post[id]')].find((post) => {
            const rect = post.getBoundingClientRect();
            return rect.bottom > bounds.top && rect.top < bounds.bottom;
        });
        return {
            width: view.firstElementChild.clientWidth,
            end: view.scrollHeight - view.clientHeight - view.scrollTop,
            anchor: first?.id,
            offset: first?.getBoundingClientRect().top - bounds.top,
        };
    });
}

async function scrollMiddle(page, viewport) {
    await viewport.evaluate((view) => { view.scrollTop = (view.scrollHeight - view.clientHeight) * 0.55; });
    await settle(page);
    const before = await layout(viewport);
    assert.ok(before.anchor, 'Find a visible post after scrolling');
    return before;
}

async function checkAnchor(t, viewport, before, description) {
    const offset = await viewport.evaluate((view, id) => {
        const post = document.getElementById(id);
        return post && view.contains(post) ? post.getBoundingClientRect().top - view.getBoundingClientRect().top : null;
    }, before.anchor);
    assert.notEqual(offset, null, `${description} keeps the anchor post rendered`);
    const drift = Math.abs(offset - before.offset);
    t.diagnostic(`${description} anchor moved ${drift.toFixed(1)} px`);
    assert.ok(drift <= 3, `${description} keeps the reading position within 3 px`);
}

test('reading mode keeps the web channel and thread in place', {
    skip: !process.env.MM_TEST_URL,
    timeout: 120_000,
}, async (t) => {
    const base = new URL(required('MM_TEST_URL'));
    assert.ok(['127.0.0.1', '[::1]', 'localhost'].includes(base.hostname) &&
        ['http:', 'https:'].includes(base.protocol) && !base.username && !base.password &&
        base.pathname === '/' && !base.search && !base.hash,
    'Use a disposable loopback Mattermost fixture');

    const {chromium} = require('playwright');
    const fixture = await prepareFixture(t, base);
    const browser = await chromium.launch({executablePath: process.env.MM_TEST_BROWSER || undefined});
    t.after(() => browser.close());
    const context = await browser.newContext({viewport: {width: 1440, height: 880}, locale: 'en-US', reducedMotion: 'reduce'});
    const enhancement = path.join(__dirname, '../enhancements/reading.js');
    await context.addInitScript({path: enhancement});
    await context.addInitScript({path: enhancement});
    await context.addCookies([
        {name: 'MMAUTHTOKEN', value: required('MM_TEST_TOKEN_A'), url: base.href},
        {name: 'MMUSERID', value: required('MM_TEST_USER_ID_A'), url: base.href},
    ]);
    const page = await context.newPage();
    page.setDefaultTimeout(12_000);

    await page.goto(new URL(fixture.route, base).href);
    const openInBrowser = page.getByRole('link', {name: 'View in Browser', exact: true});
    const toggle = page.locator(readingButton);
    await openInBrowser.or(toggle).first().waitFor();
    if (await openInBrowser.isVisible()) {
        await openInBrowser.click();
    }
    await toggle.waitFor();
    assert.equal(await toggle.getAttribute('aria-label'), 'Reading mode');
    assert.equal(await toggle.count(), 1, 'Repeated initialization leaves one reading control');

    await page.evaluate(() => { document.documentElement.lang = 'ru'; });
    await page.getByRole('button', {name: 'Режим чтения'}).waitFor();
    assert.equal(await toggle.getAttribute('title'), 'Режим чтения');

    const channel = page.locator(channelViewport);
    const thread = page.locator(threadViewport);
    const composer = page.locator('#post_textbox');
    const reply = page.locator('#reply_textbox');
    const channelDraft = 'Unsent reading mode check';
    const threadDraft = 'Unsent reading mode reply';
    const before = await scrollMiddle(page, channel);

    await page.locator('#channelHeaderFilesButton').focus();
    await page.keyboard.press('Tab');
    assert.equal(await page.evaluate(() => document.activeElement.id), 'mmac-reading-toggle');
    await page.keyboard.press('Space');
    await settle(page);
    assert.equal(await toggle.getAttribute('aria-pressed'), 'true');
    assert.equal(await page.evaluate(() => document.activeElement.id), 'mmac-reading-toggle');
    const focused = await layout(channel);
    t.diagnostic(`Wide channel content ${before.width} → ${focused.width} px`);
    assert.ok(focused.width < before.width - 100);
    await checkAnchor(t, channel, before, 'Keyboard enable');

    await composer.fill(channelDraft);
    await toggle.click();
    await settle(page);
    assert.equal(await toggle.getAttribute('aria-pressed'), 'false');
    assert.equal(await page.evaluate(() => document.activeElement.id), 'post_textbox');
    assert.equal(await composer.inputValue(), channelDraft);
    await checkAnchor(t, channel, focused, 'Pointer disable');

    await channel.evaluate((view) => { view.scrollTop = view.scrollHeight; });
    const root = page.locator(`#post_${fixture.root.id}`);
    await root.hover();
    await root.getByRole('button', {name: 'reply', exact: true}).click();
    await reply.fill(threadDraft);
    const threadBefore = await scrollMiddle(page, thread);
    await toggle.click();
    await settle(page);
    await checkAnchor(t, thread, threadBefore, 'Side thread');
    assert.ok((await layout(channel)).end <= 3, 'The channel remains at the latest post');
    assert.equal(await composer.inputValue(), channelDraft);
    assert.equal(await reply.inputValue(), threadDraft);

    await page.setViewportSize({width: 720, height: 880});
    await page.locator(`#rhsContainer ${readingButton}`).waitFor();
    assert.equal(await toggle.count(), 1);
    const narrowBefore = await scrollMiddle(page, thread);
    await toggle.click();
    await settle(page);
    const narrowAfter = await layout(thread);
    t.diagnostic(`720 px thread content ${narrowBefore.width} → ${narrowAfter.width} px`);
    assert.ok(narrowBefore.width < narrowAfter.width);
    await checkAnchor(t, thread, narrowBefore, 'Narrow thread');
    assert.equal(await reply.inputValue(), threadDraft);

    await page.locator('#sbrSidebarCollapse:visible, #rhsCloseButton:visible').click();
    await page.locator(`.navbar-header ${readingButton}`).waitFor();
    assert.equal(await composer.inputValue(), channelDraft);
    await toggle.click();
    await page.locator('.navbar-header > .navbar-toggle:not(.navbar-right__icon)').click();
    await page.locator(`#sidebar-left a[href="${fixture.town}"]`).click();
    await toggle.waitFor();
    assert.equal(new URL(page.url()).pathname, fixture.town);
    assert.equal(await toggle.getAttribute('aria-pressed'), 'true');
    assert.equal(await toggle.count(), 1, 'Switching channels leaves one reading control');

    await page.reload();
    await openInBrowser.or(toggle).first().waitFor();
    if (await openInBrowser.isVisible()) {
        await openInBrowser.click();
    }
    await toggle.waitFor();
    assert.equal(await toggle.getAttribute('aria-pressed'), 'true', 'The same workspace remembers reading mode');

    await page.goto('about:blank');
    assert.equal(await toggle.count(), 0, 'Unsupported views have no reading control');
});
