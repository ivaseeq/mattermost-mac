const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const path = require('node:path');
const {after, before, test} = require('node:test');

// Use an existing Playwright installation, or set MM_PLAYWRIGHT_MODULE to its
// absolute path. Browser-level checks are optional for the dependency-free suite.
let playwright;
try {
    playwright = require(process.env.MM_PLAYWRIGHT_MODULE || 'playwright');
} catch (error) {
    if (error.code !== 'MODULE_NOT_FOUND' || process.env.MM_PLAYWRIGHT_MODULE || process.env.MM_TEST_URL) {
        throw error;
    }
    test('workspace browser tests', {skip: 'Playwright is unavailable'}, () => {});
    return;
}
const engine = process.env.MM_WORKSPACE_ENGINE || 'chromium';
const source = readFileSync(path.join(__dirname, '../enhancements/workspace.js'), 'utf8');
const origin = 'http://workspace.test';
const launcherTag = 'mattermost-workspace-commands';
const installation = (allowedOrigin, base = '/') => `
    (() => {
        if (window.top !== window || window.location.origin !== ${JSON.stringify(allowedOrigin)}) return;
        const base = ${JSON.stringify(base)};
        const path = window.location.pathname;
        if (path !== base.slice(0, -1) && !path.startsWith(base)) return;
        ${source}
    })();
`;
const launchOptions = process.env.MM_WORKSPACE_BROWSER ? {executablePath: process.env.MM_WORKSPACE_BROWSER} : {};
let browser;

before(async () => { browser = await playwright[engine].launch(launchOptions); });
after(async () => { await browser?.close(); });

const fixtureHeader = `
    <header id="global-header">
        <div id="RightControlsContainer">
            <button id="nativeButton" type="button">Native button</button>
            <button aria-controls="searchContainer"><i class="icon-bookmark-outline"></i></button>
        </div>
    </header>
`;
const fixture = `<!doctype html>
    <html lang="en"><body><main>
        ${fixtureHeader}
        <button id="SidebarChannelNavigatorButton" onclick="window.findInvoked = true">Find channel</button>
        <button id="channelHeaderFilesButton">Channel files</button>
        <textarea id="post_textbox"></textarea>
    </main></body></html>`;

async function withFixture(callback, options = {}) {
    const context = await browser.newContext({locale: options.locale || 'en-US'});
    try {
        const script = options.wrapper === false ? source : installation(options.allowedOrigin || origin, options.base);
        await context.addInitScript({content: script});
        await context.route('**/*', route => route.fulfill({
            contentType: 'text/html',
            body: options.html || fixture,
        }));
        const page = await context.newPage();
        await page.goto(options.url || origin);
        await callback(page);
    } finally {
        await context.close();
    }
}

const launcher = page => page.getByRole('button', {name: 'Commands', exact: true});
const palette = page => page.getByRole('dialog', {name: 'Command palette'});
const search = page => palette(page).getByRole('combobox', {name: 'Search commands'});

test('installs only on the configured origin and only in the main document', async () => {
    await withFixture(async page => {
        await page.locator('#nativeButton').focus();
        await page.keyboard.press('Meta+Shift+p');
        assert.equal(await page.locator(launcherTag).count(), 0);
    }, {url: 'http://different-workspace.test'});
    await withFixture(async page => {
        assert.equal(await page.locator(launcherTag).count(), 0);
    }, {wrapper: false});
    await withFixture(async page => {
        await launcher(page).waitFor();
        await page.evaluate(installation(origin));
        assert.equal(await page.locator(launcherTag).count(), 1);
        await page.evaluate(() => {
            const frame = document.createElement('iframe');
            frame.src = '/embedded';
            document.body.append(frame);
        });
        await page.frameLocator('iframe').locator('#nativeButton').waitFor();
        assert.equal(await page.frameLocator('iframe').locator(launcherTag).count(), 0);
    });
    await withFixture(async page => {
        await launcher(page).waitFor();
        await page.evaluate(() => history.pushState({}, '', '/elsewhere'));
        await launcher(page).waitFor({state: 'detached'});
    }, {base: '/mattermost/', url: origin + '/mattermost/team'});
});

test('supports keyboard selection, text filtering, pointer actions and Escape focus restoration', async () => {
    await withFixture(async page => {
        await page.locator('#nativeButton').focus();
        await page.keyboard.press('Meta+Shift+p');
        await search(page).waitFor();
        assert.equal(await search(page).evaluate(el => el.getRootNode().activeElement === el), true);
        await search(page).press('ArrowDown');
        const selected = palette(page).getByRole('option', {selected: true});
        assert.equal(await selected.textContent(), 'Open saved messages');
        await search(page).press('ArrowUp');
        await search(page).press('Enter');
        await palette(page).waitFor({state: 'hidden'});
        assert.equal(await page.evaluate(() => window.findInvoked), true);

        await page.locator('#nativeButton').focus();
        await page.keyboard.press('Meta+Shift+p');
        await search(page).fill('no results');
        assert.equal(await palette(page).getByRole('status').textContent(), 'No matching commands.');
        await search(page).press('Escape');
        await palette(page).waitFor({state: 'hidden'});
        assert.equal(await page.evaluate(() => document.activeElement.id), 'nativeButton');

        const composer = page.locator('#post_textbox');
        await composer.fill('keep this draft');
        await page.keyboard.press('Meta+Shift+p');
        assert.equal(await palette(page).isVisible(), false);
        await launcher(page).click();
        await search(page).fill('write');
        await palette(page).getByRole('option', {name: 'Focus the message composer'}).click();
        assert.equal(await page.evaluate(() => document.activeElement.id), 'post_textbox');
        assert.equal(await composer.inputValue(), 'keep this draft');
    });
});

test('leaves IME and app dialogs alone and resolves missing controls on use', async () => {
    await withFixture(async page => {
        const hotkey = {key: 'P', code: 'KeyP', metaKey: true, shiftKey: true, bubbles: true, cancelable: true};
        assert.equal(await page.locator('#nativeButton').dispatchEvent('keydown', {...hotkey, isComposing: true}).then(() => palette(page).isVisible()), false);

        await page.evaluate(() => {
            const appDialog = document.createElement('dialog');
            appDialog.id = 'product-dialog';
            appDialog.innerHTML = '<button autofocus>App dialog</button>';
            document.body.append(appDialog);
            appDialog.showModal();
        });
        await page.keyboard.press('Meta+Shift+p');
        assert.equal(await palette(page).isVisible(), false);
        await page.locator('#product-dialog').evaluate(el => el.close());

        await launcher(page).click();
        await search(page).fill('channel files');
        await search(page).dispatchEvent('compositionstart');
        await search(page).press('Enter');
        assert.equal(await palette(page).isVisible(), true);
        await search(page).dispatchEvent('compositionend');
        await page.locator('#channelHeaderFilesButton').evaluate(el => el.remove());
        await search(page).press('Enter');
        assert.equal(await palette(page).getByRole('status').textContent(), 'This command is unavailable in the current view.');
        await palette(page).getByRole('button', {name: 'Close command palette'}).click();
    });
});

test('remounts after a SPA header replacement and prefers the server document language', async () => {
    await withFixture(async page => {
        await launcher(page).click();
        await page.evaluate(header => {
            history.pushState({}, '', '/team/threads');
            document.getElementById('global-header').outerHTML = header;
            document.getElementById('post_textbox').remove();
            document.documentElement.lang = 'ru-RU';
        }, fixtureHeader);

        const translatedLauncher = page.getByRole('button', {name: 'Команды', exact: true});
        await translatedLauncher.click();
        const translatedPalette = page.getByRole('dialog', {name: 'Палитра команд'});
        await translatedPalette.getByRole('combobox', {name: 'Поиск команд'}).fill('закладки');
        assert.equal(await translatedPalette.getByRole('option').textContent(), 'Открыть сохранённые сообщения');
        assert.equal(await page.locator(launcherTag).count(), 1);
    });
    await withFixture(async page => {
        await page.getByRole('button', {name: 'Команды', exact: true}).waitFor();
    }, {locale: 'ru-RU', html: fixture.replace(' lang="en"', '')});
});

test('does not scan the DOM when the timeline changes', async () => {
    await withFixture(async page => {
        await launcher(page).waitFor();
        const scans = await page.evaluate(async () => {
            let queries = 0;
            const original = document.querySelector;
            document.querySelector = function(selector) {
                queries += 1;
                return original.call(this, selector);
            };
            try {
                const timeline = document.createElement('div');
                document.body.append(timeline);
                for (let row = 0; row < 100; row++) {
                    timeline.append(document.createElement('article'));
                }
                await new Promise(resolve => setTimeout(resolve, 850));
            } finally {
                document.querySelector = original;
            }
            return queries;
        });
        assert.equal(scans, 0);
    });
});

// Run with the local synthetic fixture variables from integration/fixture.py.
// Chrome from the existing installation can be selected with MM_WORKSPACE_BROWSER.
test('invokes original controls on the custom Mattermost webapp', {
    skip: !process.env.MM_TEST_URL,
    timeout: 45000,
}, async () => {
    const server = new URL(process.env.MM_TEST_URL);
    assert.equal(server.protocol, 'http:');
    assert.equal(server.hostname, '127.0.0.1', 'Use a disposable loopback fixture or local port forward.');
    const username = process.env.MM_TEST_USER_A;
    const password = process.env.MM_TEST_PASSWORD_A;
    assert.ok(username && password, 'Load the fixture credentials.');
    const context = await browser.newContext({locale: 'en-US', viewport: {width: 1220, height: 800}});
    try {
        await context.addInitScript({content: installation(server.origin)});
        let page = await context.newPage();
        await page.goto(new URL('/login', server).href);
        const browserChoice = page.getByRole('link', {name: 'View in Browser', exact: true});
        await page.locator('#input_password-input').or(browserChoice).first().waitFor({timeout: 10000});
        if (await browserChoice.isVisible()) {
            const popup = context.waitForEvent('page', {timeout: 4000}).catch(() => null);
            await browserChoice.click();
            page = await popup || page;
        }
        await page.locator('#input_password-input').waitFor({timeout: 10000});
        assert.equal(await launcher(page).isVisible(), false);
        await page.locator('#input_loginId').fill(username);
        await page.locator('#input_password-input').fill(password);
        await page.getByRole('button', {name: /^log in$|^sign in$/i}).click();
        await page.locator('#SidebarChannelNavigatorButton').waitFor({timeout: 15000});
        await page.locator('#post_textbox').waitFor();
        const channelPath = new URL(page.url()).pathname;
        const documentStart = await page.evaluate(() => performance.timeOrigin);
        assert.match(channelPath, /\/channels\//);
        await launcher(page).waitFor();

        await page.locator('#product_switch_menu').focus();
        await page.keyboard.press('Meta+Shift+p');
        await search(page).waitFor();
        await search(page).press('Escape');
        await palette(page).waitFor({state: 'hidden'});
        assert.equal(await page.evaluate(() => document.activeElement.id), 'product_switch_menu');

        async function choose(label) {
            await launcher(page).click();
            await palette(page).getByRole('option', {name: label, exact: true}).click();
            await palette(page).waitFor({state: 'hidden'});
        }

        await choose('Find a channel');
        await page.locator('#quickSwitchInput').waitFor();
        await page.locator('#quickSwitchInput').press('Escape');
        await page.locator('#quickSwitchModal').waitFor({state: 'hidden'});

        await choose('Focus the message composer');
        assert.equal(await page.evaluate(() => document.activeElement.id), 'post_textbox');
        await page.keyboard.press('Meta+Shift+p');
        assert.equal(await palette(page).isVisible(), false);

        await choose('Open channel files');
        await page.locator('#searchContainer #rhsPanelTitle').filter({hasText: /^Files$/}).first().waitFor();
        await choose('Open saved messages');
        await page.locator('#searchContainer #rhsPanelTitle').filter({hasText: /^Saved messages$/i}).first().waitFor();
        await choose('Open recent mentions');
        await page.locator('#searchContainer #rhsPanelTitle').filter({hasText: /^Recent mentions$/i}).first().waitFor();
        await choose('Search messages');
        const appSearch = page.getByRole('dialog', {name: 'Search box'});
        await appSearch.waitFor();
        await page.keyboard.press('Escape');
        await appSearch.waitFor({state: 'hidden'});

        await choose('Open Threads');
        await page.waitForURL(url => url.pathname.endsWith('/threads'));
        await launcher(page).click();
        await search(page).waitFor();
        assert.equal(await palette(page).getByRole('option', {name: 'Focus the message composer'}).count(), 0);
        await search(page).press('Escape');
        await palette(page).waitFor({state: 'hidden'});
        await page.locator(`a[href="${channelPath}"]`).first().click();
        await page.waitForURL(url => url.pathname === channelPath);
        await choose('Focus the message composer');
        assert.equal(await page.evaluate(() => document.activeElement.id), 'post_textbox');
        assert.equal(await page.evaluate(() => performance.timeOrigin), documentStart);
        await choose('Start a direct message');
        await page.waitForFunction(() => /^react-select-\d+-input$/.test(document.activeElement.id));
    } finally {
        await context.close();
    }
});
