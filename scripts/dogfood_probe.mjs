#!/usr/bin/env node
// Autonomous Headless Browser UX, Layout & Anti-Bloat Dogfood Probe for LastCorp (Grokbot Agent-First UI).
// Uses pure headless Chromium (`chrome-headless-shell` / `headless: true`) — zero GUI windows, zero focus steal.

import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { createRequire } from 'node:module';

const home = os.homedir();
const targetUrl = process.env.LAST_CORP_URL || 'http://127.0.0.1:3000/';

function loadPlaywright() {
  const candidates = [
    path.join(home, '.hermes/hermes-agent/node_modules/playwright'),
    path.join(home, '.grok/marketplace-cache/783232b622f8182e/external_plugins/playwright/node_modules/playwright'),
  ];
  const npxRoot = path.join(home, '.npm/_npx');
  if (fs.existsSync(npxRoot)) {
    for (const d of fs.readdirSync(npxRoot)) {
      candidates.push(path.join(npxRoot, d, 'node_modules/playwright'));
    }
  }
  for (const c of candidates) {
    if (fs.existsSync(c)) {
      const req = createRequire(path.join(c, 'package.json'));
      return req('.');
    }
  }
  const fallbackReq = createRequire(import.meta.url);
  return fallbackReq('playwright');
}

function resolveHeadlessExecutable() {
  const cacheRoot = path.join(home, 'Library/Caches/ms-playwright');
  if (fs.existsSync(cacheRoot)) {
    const dirs = fs.readdirSync(cacheRoot)
      .filter(d => d.startsWith('chromium_headless_shell-'))
      .sort()
      .reverse();
    for (const d of dirs) {
      const bin = path.join(cacheRoot, d, 'chrome-headless-shell-mac-arm64/chrome-headless-shell');
      if (fs.existsSync(bin)) return bin;
    }
  }
  return undefined;
}

async function runDogfoodAudit() {
  const t0 = Date.now();
  const { chromium } = loadPlaywright();
  const executablePath = resolveHeadlessExecutable();

  const browser = await chromium.launch({
    headless: true,
    ...(executablePath ? { executablePath } : {}),
    args: ['--no-sandbox', '--disable-gpu', '--hide-scrollbars=false'],
  });

  const issues = [];
  const addIssue = (code, severity, selector, summary, measured = {}) => {
    if (!issues.some(i => i.code === code && i.selector === selector)) {
      issues.push({ code, severity, selector, summary, measured });
    }
  };

  const consoleErrors = [];
  const failedRequests = [];
  const checkedViews = [];

  try {
    const context = await browser.newContext({
      viewport: { width: 1280, height: 820 },
      colorScheme: 'dark',
    });
    const page = await context.newPage();

    page.on('console', msg => {
      if (msg.type() === 'error') consoleErrors.push(msg.text());
    });
    page.on('pageerror', err => {
      consoleErrors.push(String(err?.message || err));
    });
    page.on('response', resp => {
      if (resp.status() >= 400 && resp.url().startsWith(targetUrl.replace(/\/$/, ''))) {
        failedRequests.push(`${resp.status()} ${resp.url()}`);
      }
    });

    await page.goto(targetUrl, { waitUntil: 'domcontentloaded', timeout: 15000 });
    await page.waitForSelector('.sidebar', { state: 'visible', timeout: 20000 });

    const ensureTeammatesView = async () => {
      const btnVisible = await page.locator('.sidebar .teammate-btn').first().isVisible().catch(() => false);
      const agentVisible = await page.locator('#stage-agent').first().isVisible().catch(() => false);
      if (btnVisible && agentVisible) return;

      const navToggleSelectors = [
        '#nav-teammates',
        '#nav-company',
        '#nav-chat',
        '[data-stage="agent"]',
        '.sidebar button:has-text("Teammates")',
        '.sidebar button:has-text("Company")',
        '.sidebar button:has-text("Chat")',
        'button:has-text("Back to Agent")',
      ];
      for (const sel of navToggleSelectors) {
        const toggle = page.locator(sel).first();
        if (await toggle.isVisible().catch(() => false)) {
          await toggle.click().catch(() => {});
          break;
        }
      }
      await page.evaluate(() => {
        const agentStage = document.getElementById('stage-agent');
        if (agentStage && agentStage.hidden && typeof window.switchStage === 'function') {
          window.switchStage('agent');
        }
      }).catch(() => {});
    };

    await ensureTeammatesView();
    await page.waitForSelector('.sidebar .teammate-btn', { state: 'visible', timeout: 20000 });
    await ensureTeammatesView();
    await page.waitForTimeout(600);

    // 1. Dark-Mode Color-Scheme, Scrollbar Hygiene & Hidden-Attribute Integrity
    const darkThemeAudit = await page.evaluate(() => {
      const root = document.documentElement;
      const theme = root.getAttribute('data-theme');
      const cs = getComputedStyle(root).colorScheme;
      const horizontalLeakPanes = [];
      for (const el of document.querySelectorAll('.thin-scroll, .sidebar, .main-stage')) {
        if (el.clientWidth > 0 && el.scrollWidth > el.clientWidth + 6) {
          horizontalLeakPanes.push({
            id: el.id || el.className || 'pane',
            scrollWidth: el.scrollWidth,
            clientWidth: el.clientWidth,
          });
        }
      }
      const hiddenLeaks = [];
      for (const el of document.querySelectorAll('[hidden]')) {
        if (getComputedStyle(el).display !== 'none') {
          hiddenLeaks.push(el.id || el.className || el.tagName);
        }
      }
      return { theme, colorScheme: cs, horizontalLeakPanes, hiddenLeaks };
    });

    if (darkThemeAudit.theme === 'dark' && !String(darkThemeAudit.colorScheme || '').includes('dark')) {
      addIssue(
        'dark_scrollbar_color_scheme',
        'high',
        ':root[data-theme="dark"]',
        `Dark mode root has computed color-scheme "${darkThemeAudit.colorScheme}" instead of "dark".`,
        darkThemeAudit
      );
    }
    for (const leak of darkThemeAudit.horizontalLeakPanes) {
      addIssue(
        'pane_horizontal_overflow',
        'medium',
        leak.id,
        `Pane "${leak.id}" overflows horizontally (${leak.scrollWidth}px > ${leak.clientWidth}px).`,
        leak
      );
    }
    if (darkThemeAudit.hiddenLeaks.length > 0) {
      addIssue(
        'hidden_element_still_visible',
        'high',
        '[hidden]',
        `Elements with [hidden] attribute are still visible: ${darkThemeAudit.hiddenLeaks.join(', ')}`,
        darkThemeAudit.hiddenLeaks
      );
    }

    // 2. Agent Header, Sidebar Bounds & Anti-Bloat Control Budget at 1280px & 1440px
    for (const vw of [1280, 1440]) {
      await page.setViewportSize({ width: vw, height: 860 });
      await page.waitForTimeout(100);
      const layoutAudit = await page.evaluate((winW) => {
        const header = document.querySelector('#stage-agent .agent-header');
        const sidebar = document.querySelector('.sidebar');
        if (!header || !sidebar) return { missing: true };

        const clipped = [];
        const occluded = [];
        const visibleHeaderButtons = [];

        for (const btn of header.querySelectorAll('button')) {
          const st = getComputedStyle(btn);
          if (st.display === 'none' || st.visibility === 'hidden') continue;
          const r = btn.getBoundingClientRect();
          if (r.width === 0 || r.height === 0) continue;
          const label = (btn.textContent || btn.id || '').trim().replace(/\s+/g, ' ').slice(0, 30);
          visibleHeaderButtons.push(label);
          if (r.right > winW + 2 || r.left < -2) {
            clipped.push({ label, left: Math.round(r.left), right: Math.round(r.right), viewportWidth: winW });
          } else {
            const hit = document.elementFromPoint(r.left + r.width / 2, r.top + r.height / 2);
            if (hit && hit !== btn && !btn.contains(hit) && !hit.contains(btn)) {
              occluded.push({ label, coveredBy: (hit.id || hit.className || hit.tagName || '').toString().slice(0, 32) });
            }
          }
        }

        const crushedNames = [];
        for (const lbl of sidebar.querySelectorAll('.agent-name-label')) {
          const txt = (lbl.textContent || '').trim();
          const r = lbl.getBoundingClientRect();
          if (txt.length >= 2 && (lbl.scrollWidth > lbl.clientWidth + 2 || r.width < 40)) {
            crushedNames.push({ agent: txt, renderedWidth: Math.round(r.width), neededWidth: lbl.scrollWidth });
          }
        }

        const diagBackdrop = document.getElementById('diagnostics-backdrop');
        const diagVisibleOnLanding = diagBackdrop && getComputedStyle(diagBackdrop).display !== 'none';

        return {
          clipped,
          occluded,
          headerButtonCount: visibleHeaderButtons.length,
          crushedNames,
          diagVisibleOnLanding,
        };
      }, vw);

      if (layoutAudit.missing) {
        addIssue('missing_agent_shell', 'high', '.agent-header', 'Primary Agent Workspace shell is missing.');
        continue;
      }
      if (layoutAudit.clipped.length > 0) {
        addIssue(
          'header_controls_clipped_offscreen',
          'high',
          `.agent-header@${vw}px`,
          `At ${vw}px, ${layoutAudit.clipped.length} header control(s) are clipped offscreen.`,
          layoutAudit.clipped
        );
      }
      if (layoutAudit.occluded.length > 0) {
        addIssue(
          'header_control_occluded',
          'high',
          `.agent-header@${vw}px`,
          `At ${vw}px, ${layoutAudit.occluded.length} header control(s) are covered by another element.`,
          layoutAudit.occluded
        );
      }
      if (layoutAudit.headerButtonCount > 8) {
        addIssue(
          'agent_header_bloat',
          'medium',
          '.agent-header',
          `Agent header has ${layoutAudit.headerButtonCount} buttons (max budget is 8 to keep Grokbot minimalism).`,
          { headerButtonCount: layoutAudit.headerButtonCount }
        );
      }
      if (layoutAudit.crushedNames.length > 0) {
        addIssue(
          'roster_agent_names_crushed',
          'high',
          '.agent-name-label',
          `${layoutAudit.crushedNames.length} teammate name(s) in the sidebar are crushed/ellipsized.`,
          layoutAudit.crushedNames
        );
      }
      if (layoutAudit.diagVisibleOnLanding) {
        addIssue(
          'diagnostics_open_by_default',
          'high',
          '#diagnostics-backdrop',
          'Diagnostics drawer must remain tucked away by default on load.'
        );
      }
    }

    // 3. Exercise Teammate Switching, Agent Tabs, Shipped, Briefing, and Tucked-Away Diagnostics Drawer
    await page.setViewportSize({ width: 1440, height: 900 });

    // Select a Domain Guardian and walk its 3 tabs
    await page.evaluate(() => window.selectAgent && window.selectAgent('LastDBGuardian'));
    await page.waitForTimeout(150);
    checkedViews.push('agent:LastDBGuardian:chat');

    for (const tab of ['work', 'docs', 'chat']) {
      await page.evaluate((t) => window.switchAgentTab && window.switchAgentTab(t), tab);
      await page.waitForTimeout(90);
      checkedViews.push(`agent:tab:${tab}`);
    }

    // Switch to Shipped & Daily Briefing stages
    for (const stage of ['shipped', 'digest', 'agent']) {
      await page.evaluate((s) => window.switchStage && window.switchStage(s), stage);
      await page.waitForTimeout(100);
      const visible = await page.evaluate((s) => {
        const el = document.getElementById(`stage-${s}`);
        return Boolean(el && !el.hidden && getComputedStyle(el).display !== 'none');
      }, stage);
      checkedViews.push(`stage:${stage}`);
      if (!visible) {
        addIssue('stage_switch_failed', 'high', `#stage-${stage}`, `Switching to stage "${stage}" did not show #stage-${stage}.`);
      }
    }

    // Exercise Diagnostics drawer (⌘D) across all 4 diagnostic tabs, then close
    for (const dtab of ['router', 'ledger', 'contracts', 'dogfood']) {
      await page.evaluate((t) => window.openDiagnostics && window.openDiagnostics(t), dtab);
      await page.waitForTimeout(90);
      checkedViews.push(`diagnostics:${dtab}`);
    }
    await page.evaluate(() => window.closeDiagnostics && window.closeDiagnostics());
    await page.waitForTimeout(60);

    // 4. Verify Light/Dark Theme Toggle & Color-Scheme
    await page.evaluate(() => window.toggleTheme && window.toggleTheme());
    await page.waitForTimeout(60);
    const lightScheme = await page.evaluate(() => getComputedStyle(document.documentElement).colorScheme);
    if (!String(lightScheme || '').includes('light') && lightScheme !== 'normal') {
      addIssue('light_theme_color_scheme', 'low', ':root[data-theme="light"]', `Light theme computed colorScheme is "${lightScheme}".`);
    }
    await page.evaluate(() => window.toggleTheme && window.toggleTheme());

    if (consoleErrors.length > 0) {
      addIssue('js_console_errors', 'high', 'window.console', `${consoleErrors.length} JS error(s): ${consoleErrors[0]}`, { consoleErrors });
    }
    if (failedRequests.length > 0) {
      addIssue('http_api_errors', 'high', 'network', `${failedRequests.length} failed HTTP request(s): ${failedRequests[0]}`, { failedRequests });
    }

    await context.close();
  } finally {
    await browser.close();
  }

  const report = {
    checked_at: new Date().toISOString(),
    target_url: targetUrl,
    status: issues.length === 0 ? 'healthy' : 'issues_found',
    issue_count: issues.length,
    checked_views: checkedViews,
    console_errors: consoleErrors.length,
    failed_requests: failedRequests.length,
    elapsed_ms: Date.now() - t0,
    issues,
  };
  process.stdout.write(JSON.stringify(report, null, 2) + '\n');
}

runDogfoodAudit().catch(err => {
  process.stdout.write(JSON.stringify({
    checked_at: new Date().toISOString(),
    target_url: targetUrl,
    status: 'probe_error',
    issue_count: 1,
    elapsed_ms: 0,
    issues: [{
      code: 'dogfood_probe_exception',
      severity: 'high',
      selector: 'dogfood_probe.mjs',
      summary: String(err?.stack || err),
    }],
  }, null, 2) + '\n');
  process.exit(0);
});
