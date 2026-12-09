// LastCorp Interactive Studio Suite — Unified Frontend Surfaces (A–G)
// Self-mounts into the calm 2-zone shell after ui.html initializes.
(function () {
  'use strict';

  if (window.__lastcorpStudioMounted) return;
  window.__lastcorpStudioMounted = true;

  const STUDIO_STAGES = ['deck', 'war-room', 'floor', 'arena'];
  const READINESS_API = '/api/project-readiness';

  const feat = {
    deck: {
      loaded: false,
      loading: false,
      acting: false,
      inboxZero: false,
      cards: [],
      activeIndex: 0,
      redirectOpen: false,
      redirectText: '',
      highlights: [],
      reelHeadline: '',
    },
    warRoom: {
      loaded: false,
      loading: false,
      discussing: false,
      approving: false,
      discussStartedAt: 0,
      discussTicker: null,
      autoPick: true,
      selectedAgents: ['CEO', 'CTO', 'COO'],
      sessionId: '',
      topic: '',
      messages: [],
      planHeadline: '',
      planId: '',
      tasks: [],
      sessions: [],
    },
    floor: {
      loaded: false,
      loading: false,
      activeCoders: 0,
      watchingCi: 0,
      needsFounder: 0,
      monitoring: 0,
      stations: [],
      arcs: [],
    },
    arena: {
      tab: 'scorecards', // 'scorecards' | 'bakeoff' | 'chaos'
      scorecards: {
        loaded: false,
        loading: false,
        fetchedAt: 0,
        items: [],
        summary: {},
      },
      bakeoff: {
        loaded: false,
        loading: false,
        starting: false,
        pickingId: '',
        formOpen: true,
        items: [],
        pollTimer: null,
      },
      chaos: {
        loaded: false,
        loading: false,
        running: false,
        selectedTarget: 'lastcorp',
        targets: [],
        probes: [],
        summary: null,
      },
    },
    spectator: {
      open: false,
      loadingList: false,
      loadingDetail: false,
      nudging: false,
      fetchedListAt: 0,
      sessions: [],
      activeItemId: '',
      selectedFile: '',
      detail: null,
      pollTimer: null,
    },
    readiness: {
      loaded: false,
      loading: false,
      collapsed: false,
      promotingSlug: '',
      cliName: '',
      projects: [],
    },
  };

  // Safe bridges to ui.html lexical globals
  function appUi() {
    /* global ui */
    return typeof ui !== 'undefined' && ui ? ui : (window.ui || {});
  }

  function escHtml(val) {
    if (typeof window.esc === 'function') return window.esc(val);
    return String(val ?? '')
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function agentMeta(agentOrId) {
    if (typeof window.friendlyMeta === 'function') return window.friendlyMeta(agentOrId);
    const id = typeof agentOrId === 'string' ? agentOrId : (agentOrId?.agent_id || 'Agent');
    return { id, name: id, badge: id.slice(0, 2).toUpperCase(), role: 'Teammate', group: 'Teammates' };
  }

  function fmtRelTime(iso) {
    if (typeof window.relTime === 'function') return window.relTime(iso);
    return String(iso || '');
  }

  function fmtMd(md) {
    if (typeof window.renderMarkdown === 'function') return window.renderMarkdown(md);
    return `<div class="md-body"><p>${escHtml(md)}</p></div>`;
  }

  function toast(msg) {
    if (typeof window.showToast === 'function') window.showToast(msg);
  }

  function fmtSecs(secs) {
    if (typeof window.fmtAgeSecs === 'function') return window.fmtAgeSecs(secs);
    if (secs === null || secs === undefined) return '';
    const n = Number(secs);
    if (Number.isNaN(n)) return '';
    if (n < 60) return `${Math.round(n)}s`;
    if (n < 3600) return `${Math.floor(n / 60)}m`;
    return `${Math.floor(n / 3600)}h`;
  }

  function roleAccentColor(agentId) {
    const id = String(agentId || '');
    if (id === 'CEO') return '#f59e0b';
    if (id === 'CTO') return '#8b5cf6';
    if (id === 'COO') return '#10b981';
    if (id.includes('LastDB')) return '#3b82f6';
    if (id.includes('Website')) return '#06b6d4';
    if (id.includes('Observability')) return '#f97316';
    if (id.includes('Dogfood')) return '#ec4899';
    if (id.includes('App')) return '#22c55e';
    return '#4f8cff';
  }

  // Derive pending decisions & live coding state directly from already-loaded overview
  // so sidebar badges stay accurate with zero extra background polling.
  function countOverviewPendingDecisions() {
    if (feat.deck.loaded) return feat.deck.cards.length;
    const items = appUi().overview?.work_items || [];
    let count = 0;
    for (const w of items) {
      if (w.finished || ['completed', 'rejected'].includes(w.work_status)) continue;
      const run = w.worker_run || {};
      const sig = `${run.signal_output || ''} ${run.last_error || ''}`;
      if (
        w.work_status === 'waiting_on_founder' ||
        w.approval_needed ||
        ['agent_paused', 'needs_attention'].includes(w.work_status) ||
        run.exec_stage === 'failed' ||
        (w.work_status === 'pr_open' && (sig.includes('REVIEW_REQUIRED') || sig.includes('mergeStateStatus=BLOCKED')))
      ) {
        count += 1;
      }
    }
    return count;
  }

  function countOverviewActiveCoders() {
    if (feat.floor.loaded && typeof feat.floor.activeCoders === 'number') {
      return feat.floor.activeCoders;
    }
    const items = appUi().overview?.work_items || [];
    const coding = items.filter(w => !w.finished && w.work_status === 'executing').length;
    const pendingChats = Object.keys(appUi().pendingChats || {}).length;
    return coding + pendingChats;
  }

  // ============================================================================
  // 1. DOM Mounting: Sidebar Studio Nav + 4 Stage Views + Spectator Drawer + Strip
  // ============================================================================
  function mountStudioShell() {
    // 1A. Extend .sidebar-footer right above #nav-projects
    const footer = document.querySelector('.sidebar-footer');
    const navProjects = document.getElementById('nav-projects');
    if (footer && !document.getElementById('lc-studio-nav-group')) {
      const studioGroup = document.createElement('div');
      studioGroup.className = 'lc-studio-nav-group';
      studioGroup.id = 'lc-studio-nav-group';
      studioGroup.innerHTML = `
        <div class="lc-studio-group-head">
          <span class="lc-studio-group-label">Studio</span>
          <button type="button" class="lc-teammates-return-btn" id="nav-teammates" data-stage="agent" onclick="switchStage('agent')" hidden>← Teammates</button>
        </div>
        <button type="button" class="side-nav-btn" id="nav-deck" onclick="switchStage('deck')">
          <span class="lc-nav-label-wrap"><span class="lc-nav-icon">☕</span><span>Morning Deck</span></span>
          <span class="lc-nav-badge" id="nav-deck-count">0</span>
        </button>
        <button type="button" class="side-nav-btn" id="nav-war-room" onclick="switchStage('war-room')">
          <span class="lc-nav-label-wrap"><span class="lc-nav-icon">🎙️</span><span>War Room</span></span>
        </button>
        <button type="button" class="side-nav-btn" id="nav-floor" onclick="switchStage('floor')">
          <span class="lc-nav-label-wrap"><span class="lc-nav-icon">🏢</span><span>Company Floor</span></span>
          <span class="lc-live-coding-dot" id="nav-floor-dot" title="Live coding pulse"></span>
        </button>
        <button type="button" class="side-nav-btn" id="nav-arena" onclick="switchStage('arena')">
          <span class="lc-nav-label-wrap"><span class="lc-nav-icon">⚔️</span><span>Arena &amp; Scorecards</span></span>
        </button>
      `;
      if (navProjects) {
        footer.insertBefore(studioGroup, navProjects);
      } else {
        footer.prepend(studioGroup);
      }
    }

    // 1B. Contextual Enhancement G: Compact Career Badges Strip below #stage-agent .agent-header
    const stageAgent = document.getElementById('stage-agent');
    const agentHeader = stageAgent?.querySelector('.agent-header');
    if (stageAgent && agentHeader && !document.getElementById('agent-career-strip')) {
      const strip = document.createElement('div');
      strip.className = 'lc-career-strip';
      strip.id = 'agent-career-strip';
      agentHeader.insertAdjacentElement('afterend', strip);
    }

    // 1C. Contextual Enhancement F: Launch Readiness container at top of #stage-projects
    const stageProjectsInner = document.querySelector('#stage-projects .chat-messages-inner');
    if (stageProjectsInner && !document.getElementById('launch-readiness-slot')) {
      const slot = document.createElement('div');
      slot.id = 'launch-readiness-slot';
      stageProjectsInner.prepend(slot);
    }

    // 1D. Mount 4 new Stage Views inside .main-stage
    const mainStage = document.querySelector('.main-stage');
    if (mainStage) {
      if (!document.getElementById('stage-deck')) {
        const sec = document.createElement('section');
        sec.className = 'stage-view';
        sec.id = 'stage-deck';
        sec.hidden = true;
        sec.innerHTML = `
          <header class="stage-header">
            <div class="stage-header-left">
              <div class="stage-title-wrap">
                <div class="stage-title-row">
                  <h1 class="stage-title">☕ Morning Coffee Decision Deck</h1>
                  <span class="stage-role">30-Second Founder Unblock Flow</span>
                </div>
                <div class="stage-subtitle">Clear blockers with 1-key decisions — Y approve · N dismiss · R redirect · M merge PR</div>
              </div>
            </div>
            <div class="stage-header-right">
              <button type="button" class="quiet-btn" onclick="window.lcRefreshDeck()">Refresh</button>
              <button type="button" class="quiet-btn" onclick="switchStage('agent')">← Back to Agent</button>
            </div>
          </header>
          <div class="scroll-stage thin-scroll">
            <div class="lc-deck-wrap" id="lc-deck-body"></div>
          </div>
        `;
        mainStage.appendChild(sec);
      }

      if (!document.getElementById('stage-war-room')) {
        const sec = document.createElement('section');
        sec.className = 'stage-view';
        sec.id = 'stage-war-room';
        sec.hidden = true;
        sec.innerHTML = `
          <header class="stage-header">
            <div class="stage-header-left">
              <div class="stage-title-wrap">
                <div class="stage-title-row">
                  <h1 class="stage-title">🎙️ All-Hands War Room</h1>
                  <span class="stage-role">Multi-Agent Executive &amp; Guardian Roundtable</span>
                </div>
                <div class="stage-subtitle">Debate cross-domain tradeoffs together and dispatch an approved multi-PR action plan</div>
              </div>
            </div>
            <div class="stage-header-right">
              <button type="button" class="quiet-btn" onclick="window.lcRefreshWarRoom()">Reload History</button>
              <button type="button" class="quiet-btn" onclick="switchStage('agent')">← Back to Agent</button>
            </div>
          </header>
          <div class="lc-war-participants-bar" id="lc-war-participants"></div>
          <div class="chat-stream thin-scroll" id="lc-war-scroll">
            <div class="chat-messages-inner" id="lc-war-feed"></div>
          </div>
          <div class="composer-wrap">
            <div class="quick-ask-row" id="lc-war-starters">
              <button type="button" class="quick-ask-chip" onclick="window.lcSendWarPrompt('Debate top blockers & split a 3-PR plan')">Debate top blockers &amp; split a 3-PR plan</button>
              <button type="button" class="quick-ask-chip" onclick="window.lcSendWarPrompt('What is missing to promote our Alpha projects to Beta?')">What&#39;s missing to promote Alpha → Beta?</button>
              <button type="button" class="quick-ask-chip" onclick="window.lcSendWarPrompt('Audit open PR bottlenecks and assign concrete unblock owners')">Unblock open PR bottlenecks</button>
            </div>
            <form class="composer-box" onsubmit="window.lcSubmitWarDiscuss(event)">
              <textarea
                id="lc-war-input"
                class="composer-input"
                rows="1"
                placeholder="Bring a cross-cutting topic or architectural question to the roundtable…"
                onkeydown="if(event.key==='Enter'&&!event.shiftKey){event.preventDefault();window.lcSubmitWarDiscuss(event);}"
                oninput="if(window.autoGrowTextarea)window.autoGrowTextarea(this)"
              ></textarea>
              <div class="composer-controls">
                <button type="submit" class="send-btn" id="lc-war-send-btn">Convene ↑</button>
              </div>
            </form>
          </div>
        `;
        mainStage.appendChild(sec);
      }

      if (!document.getElementById('stage-floor')) {
        const sec = document.createElement('section');
        sec.className = 'stage-view';
        sec.id = 'stage-floor';
        sec.hidden = true;
        sec.innerHTML = `
          <header class="stage-header">
            <div class="stage-header-left">
              <div class="stage-title-wrap">
                <div class="stage-title-row">
                  <h1 class="stage-title">🏢 Live Company Floor</h1>
                  <span class="stage-role">Ambient Studio Pulse &amp; Inter-Agent Arcs</span>
                </div>
                <div class="stage-subtitle">Click any Guardian station to jump in or watch live worktree coding over their shoulder</div>
              </div>
            </div>
            <div class="stage-header-right">
              <button type="button" class="quiet-btn success" id="lc-floor-watch-btn" onclick="window.lcOpenSpectator()" hidden>👁 Watch Live Coding</button>
              <button type="button" class="quiet-btn" onclick="window.lcRefreshFloor()">Refresh Pulse</button>
              <button type="button" class="quiet-btn" onclick="switchStage('agent')">← Back to Agent</button>
            </div>
          </header>
          <div class="scroll-stage thin-scroll">
            <div class="centered-col wide" style="max-width:1040px;" id="lc-floor-body"></div>
          </div>
        `;
        mainStage.appendChild(sec);
      }

      if (!document.getElementById('stage-arena')) {
        const sec = document.createElement('section');
        sec.className = 'stage-view';
        sec.id = 'stage-arena';
        sec.hidden = true;
        sec.innerHTML = `
          <header class="stage-header">
            <div class="stage-header-left">
              <div class="stage-title-wrap">
                <div class="stage-title-row">
                  <h1 class="stage-title">⚔️ Arena &amp; Scorecards</h1>
                  <span class="stage-role">Career Leaderboard, 2-Worktree Bake-Offs &amp; Chaos Sprints</span>
                </div>
                <div class="stage-subtitle" id="lc-arena-subtitle">Track Guardian engineering streaks, race two strategies head-to-head, or stress-probe live targets</div>
              </div>
            </div>
            <div class="stage-header-right">
              <div class="seg-tabs" role="tablist" aria-label="Arena Subtabs">
                <button type="button" class="seg-tab active" data-arena-tab="scorecards" onclick="window.lcSwitchArenaTab('scorecards')">🏆 Guardian Scorecards</button>
                <button type="button" class="seg-tab" data-arena-tab="bakeoff" onclick="window.lcSwitchArenaTab('bakeoff')">⚔️ Two-Approach Bake-Off</button>
                <button type="button" class="seg-tab" data-arena-tab="chaos" onclick="window.lcSwitchArenaTab('chaos')">💥 Break My App</button>
              </div>
              <button type="button" class="quiet-btn" onclick="switchStage('agent')">← Back</button>
            </div>
          </header>
          <div class="scroll-stage thin-scroll">
            <div class="centered-col wide" style="max-width:1020px;" id="lc-arena-body"></div>
          </div>
        `;
        mainStage.appendChild(sec);
      }
    }

    // 1E. Mount Contextual Enhancement E: Over-the-Shoulder Live Worktree Spectator Drawer
    if (!document.getElementById('spectator-backdrop')) {
      const backdrop = document.createElement('div');
      backdrop.className = 'drawer-backdrop lc-spectator-backdrop';
      backdrop.id = 'spectator-backdrop';
      backdrop.hidden = true;
      backdrop.addEventListener('click', (e) => {
        if (e.target === backdrop) closeSpectator();
      });
      backdrop.innerHTML = `
        <aside class="lc-spectator-drawer" id="spectator-drawer" role="dialog" aria-label="Live Worktree Spectator" onclick="event.stopPropagation()">
          <header class="diag-header">
            <div style="min-width:0;flex:1;">
              <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
                <span class="lc-live-coding-dot is-live"></span>
                <span style="font-size:15px;font-weight:700;" id="lc-spec-title">Over-the-Shoulder Live Spectator</span>
                <span class="pill blue" id="lc-spec-stage-pill">live</span>
              </div>
              <div style="font-size:12px;color:var(--text-secondary);margin-top:2px;" id="lc-spec-subtitle">Inspecting active worktree file tree &amp; git diff hunks (auto-refreshes every 5s while open)</div>
            </div>
            <div style="display:flex;align-items:center;gap:8px;flex-shrink:0;">
              <select class="form-select" id="lc-spec-session-picker" style="width:auto;max-width:240px;padding:5px 9px;font-size:12px;" onchange="window.lcSelectSpectatorSession(this.value)"></select>
              <button type="button" class="quiet-btn" onclick="window.lcRefreshSpectatorNow()">Refresh</button>
              <button type="button" class="quiet-btn" onclick="window.lcCloseSpectator()">Close Esc</button>
            </div>
          </header>
          <div class="lc-spectator-body">
            <div class="lc-spectator-files thin-scroll" id="lc-spec-files"></div>
            <div class="lc-spectator-diff-pane thin-scroll" id="lc-spec-diff"></div>
          </div>
          <form class="lc-spectator-nudge-bar" onsubmit="window.lcSubmitSpectatorNudge(event, false)">
            <input
              type="text"
              id="lc-spec-nudge-input"
              class="lc-spectator-nudge-input"
              placeholder="Mid-run course-correction nudge (e.g. 'Reuse existing helper in time_util.rs, avoid adding dependency')…"
            />
            <button type="submit" class="quiet-btn primary" id="lc-spec-nudge-btn">Send Nudge</button>
            <button type="button" class="quiet-btn" id="lc-spec-restart-btn" onclick="window.lcSubmitSpectatorNudge(event, true)" title="Inject guidance and restart worker turn cleanly">Nudge &amp; Restart</button>
          </form>
        </aside>
      `;
      document.body.appendChild(backdrop);
    }
  }

  // ============================================================================
  // 2. Clean Wrappers around ui.html Navigation & Render Lifecycle
  // ============================================================================
  function installHooks() {
    const origSyncStageVisibility = window.syncStageVisibility;
    window.syncStageVisibility = function () {
      if (typeof origSyncStageVisibility === 'function') {
        origSyncStageVisibility();
      }
      const mode = appUi().stageMode || 'agent';
      for (const s of STUDIO_STAGES) {
        const el = document.getElementById(`stage-${s}`);
        if (el) el.hidden = mode !== s;
      }
      syncBakeoffPollTimer();
    };

    const origRenderSidebar = window.renderSidebar;
    window.renderSidebar = function () {
      if (typeof origRenderSidebar === 'function') {
        origRenderSidebar();
      }
      const mode = appUi().stageMode || 'agent';
      document.getElementById('nav-deck')?.classList.toggle('active', mode === 'deck');
      document.getElementById('nav-war-room')?.classList.toggle('active', mode === 'war-room');
      document.getElementById('nav-floor')?.classList.toggle('active', mode === 'floor');
      document.getElementById('nav-arena')?.classList.toggle('active', mode === 'arena');

      const backBtn = document.getElementById('nav-teammates');
      if (backBtn) {
        backBtn.hidden = mode === 'agent';
      }

      const deckBadge = document.getElementById('nav-deck-count');
      if (deckBadge) {
        const n = countOverviewPendingDecisions();
        deckBadge.textContent = String(n);
        deckBadge.classList.toggle('has-items', n > 0);
      }

      const floorDot = document.getElementById('nav-floor-dot');
      if (floorDot) {
        const coders = countOverviewActiveCoders();
        floorDot.classList.toggle('is-live', coders > 0);
        floorDot.title = coders > 0 ? `${coders} active coder(s) on the floor` : 'Floor calm — monitoring';
      }
    };

    const origSwitchStage = window.switchStage;
    window.switchStage = function (mode) {
      if (STUDIO_STAGES.includes(mode)) {
        appUi().stageMode = mode;
        window.syncStageVisibility();
        window.renderSidebar();
        history.replaceState(null, '', `#view=${encodeURIComponent(mode)}`);
        if (mode === 'deck') openDeckStage();
        else if (mode === 'war-room') openWarRoomStage();
        else if (mode === 'floor') openFloorStage();
        else if (mode === 'arena') openArenaStage();
        return;
      }
      if (typeof origSwitchStage === 'function') {
        origSwitchStage(mode);
      }
      if (mode === 'projects') {
        loadLaunchReadiness(false);
      }
    };

    const origRenderAgentWorkspace = window.renderAgentWorkspace;
    window.renderAgentWorkspace = function (forceChatRender) {
      if (typeof origRenderAgentWorkspace === 'function') {
        origRenderAgentWorkspace(forceChatRender);
      }
      renderCareerStrip();
    };

    const origSwitchAgentTab = window.switchAgentTab;
    window.switchAgentTab = function (tab) {
      if (typeof origSwitchAgentTab === 'function') {
        origSwitchAgentTab(tab);
      }
      if (tab === 'work' || tab === 'docs') {
        ensureScorecardsCached();
      }
      if (tab === 'work') {
        ensureSpectatorSessionsCached();
      }
    };

    const origRenderAgentWorkPanel = window.renderAgentWorkPanel;
    window.renderAgentWorkPanel = function () {
      if (typeof origRenderAgentWorkPanel === 'function') {
        origRenderAgentWorkPanel();
      }
      injectWorkPanelSpectatorButtons();
    };

    const origCloseModals = window.closeModals;
    window.closeModals = function () {
      if (typeof origCloseModals === 'function') {
        origCloseModals();
      }
      if (feat.spectator.open) {
        closeSpectator();
      }
    };

    const origGetCmdKEntries = window.getCmdKEntries;
    window.getCmdKEntries = function () {
      const base = typeof origGetCmdKEntries === 'function' ? origGetCmdKEntries() : [];
      const studioEntries = [
        { label: '☕ Morning Coffee Decision Deck', sub: '30-second keyboard unblock flow (Y / N / R / M)', run: () => window.switchStage('deck') },
        { label: '🎙️ All-Hands War Room', sub: 'Multi-agent executive & Guardian roundtable debate', run: () => window.switchStage('war-room') },
        { label: '🏢 Live Company Floor', sub: 'Studio pulse map & collaboration arcs', run: () => window.switchStage('floor') },
        { label: '🏆 Guardian Scorecards', sub: 'Streaks, XP ranks, First-Try Green % & awards', run: () => { feat.arena.tab = 'scorecards'; window.switchStage('arena'); } },
        { label: '⚔️ Two-Approach Bake-Off', sub: 'Race two worktree strategies head-to-head', run: () => { feat.arena.tab = 'bakeoff'; window.switchStage('arena'); } },
        { label: '💥 Break My App (Chaos Dogfood)', sub: 'Adversarial live probe sprint', run: () => { feat.arena.tab = 'chaos'; window.switchStage('arena'); } },
        { label: '👁 Live Worktree Spectator', sub: 'Watch in-flight git diffs & send mid-run nudges', run: () => openSpectator('') },
      ];
      return [...studioEntries, ...base];
    };
  }

  // ============================================================================
  // 3. SURFACE A — Morning Coffee 30-Second Decision Deck (#stage-deck)
  // ============================================================================
  function normalizeDeckPayload(data) {
    const rawCards = Array.isArray(data?.cards)
      ? data.cards
      : (Array.isArray(data?.decisions) ? data.decisions : (Array.isArray(data?.items) ? data.items : []));

    const cards = rawCards.map((c, i) => ({
      item_id: c.item_id || c.card_id || c.id || `card-${i}`,
      kind: c.kind || c.card_kind || c.decision_kind || c.work_status || 'decision',
      title: c.title || c.headline || c.item_id || 'Pending Decision',
      agent_id: c.agent_id || c.owner_agent || c.actor || 'CEO',
      domain: c.domain || c.repo || c.project || '',
      why_stuck: c.why_stuck || c.blocker_reason || c.reason || c.last_error || c.summary || 'Waiting on Founder confirmation before proceeding.',
      recommended_action: c.recommended_action || c.recommendation || c.founder_action || c.suggested_action || 'Approve to unblock execution, or Redirect with a 1-line note.',
      age_label: c.age_label || c.age || (c.age_secs !== undefined ? fmtSecs(c.age_secs) : fmtRelTime(c.updated_at || c.created_at || '')),
      pr_url: c.pr_url || '',
      pr_number: c.pr_number || '',
      diff_stat: c.diff_stat || '',
      has_worktree: Boolean(c.has_worktree || c.worktree_path || c.work_status === 'executing'),
    }));

    const reelObj = data?.highlight_reel_24h || data?.highlights_24h || data?.highlight_reel || {};
    const rawHighlights = Array.isArray(reelObj)
      ? reelObj
      : (Array.isArray(reelObj.highlights) ? reelObj.highlights : (Array.isArray(reelObj.items) ? reelObj.items : []));

    let highlights = rawHighlights.map(h => ({
      title: h.title || h.summary || 'Shipped delivery',
      actor: h.actor || h.agent_id || h.owner_agent || 'Guardian',
      domain: h.domain || h.repo || '',
      pr_url: h.pr_url || '',
      badge: h.badge || (h.pr_number ? `PR #${h.pr_number}` : 'SHIPPED'),
      timestamp: h.timestamp || h.merged_at || h.completed_at || '',
    }));

    if (!highlights.length && Array.isArray(appUi().shipped?.deliveries)) {
      highlights = appUi().shipped.deliveries.slice(0, 6).map(d => ({
        title: d.title || 'Delivery',
        actor: d.actor || 'Guardian',
        domain: d.domain || '',
        pr_url: d.pr_url || '',
        badge: d.badge || 'SHIPPED',
        timestamp: d.timestamp || '',
      }));
    }

    return {
      inboxZero: typeof data?.inbox_zero === 'boolean' ? data.inbox_zero : cards.length === 0,
      cards,
      highlights,
      reelHeadline: reelObj?.headline || reelObj?.summary || '',
    };
  }

  async function openDeckStage(force = false) {
    renderDeckStage();
    if (!feat.deck.loaded || force) {
      await fetchDecisionDeck();
    }
  }

  async function fetchDecisionDeck() {
    if (feat.deck.loading) return;
    feat.deck.loading = true;
    renderDeckStage();
    try {
      const resp = await fetch('/api/decision-deck');
      if (resp.ok) {
        const data = await resp.json();
        const norm = normalizeDeckPayload(data);
        feat.deck.cards = norm.cards;
        feat.deck.inboxZero = norm.inboxZero;
        feat.deck.highlights = norm.highlights;
        feat.deck.reelHeadline = norm.reelHeadline;
        feat.deck.loaded = true;
        if (feat.deck.activeIndex >= feat.deck.cards.length) {
          feat.deck.activeIndex = Math.max(0, feat.deck.cards.length - 1);
        }
      }
    } catch (_) {
      // Keep UI calm on transient failure
    } finally {
      feat.deck.loading = false;
      window.renderSidebar();
      renderDeckStage();
    }
  }

  function renderDeckStage() {
    const slot = document.getElementById('lc-deck-body');
    if (!slot) return;

    if (feat.deck.loading && !feat.deck.loaded) {
      slot.innerHTML = `<div class="empty-box">Brewing your Morning Decision Deck…</div>`;
      return;
    }

    const cards = feat.deck.cards;
    if (feat.deck.inboxZero || cards.length === 0) {
      const highlights = feat.deck.highlights || [];
      slot.innerHTML = `
        <div class="lc-inbox-zero">
          <div class="lc-inbox-zero-icon">☕</div>
          <h2 style="font-size:20px;font-weight:700;">☕ Inbox Zero — Everyone&#39;s Unblocked!</h2>
          <p style="font-size:13.5px;color:var(--text-secondary);max-width:520px;">
            Zero pending Founder gates or stalled Guardians. Your autonomous teammates are executing cleanly within CTO contracts.
          </p>
          ${feat.deck.reelHeadline ? `<div class="pill green" style="margin-top:4px;">${escHtml(feat.deck.reelHeadline)}</div>` : ''}
          <div style="display:flex;gap:8px;margin-top:8px;flex-wrap:wrap;justify-content:center;">
            <button type="button" class="quiet-btn" onclick="switchStage('floor')">🏢 Visit Company Floor</button>
            <button type="button" class="quiet-btn" onclick="switchStage('war-room')">🎙️ Convene War Room</button>
            <button type="button" class="quiet-btn" onclick="switchStage('shipped')">View Full Shipped Feed →</button>
          </div>
        </div>

        <div class="lc-highlight-reel">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;">
            <div>
              <div class="section-title" style="margin-bottom:2px;">✨ 24h Shipped Highlight Reel</div>
              <div class="section-desc" style="margin-bottom:0;">What your Guardians merged &amp; verified over the last 24 hours</div>
            </div>
            <span class="pill green">${highlights.length} highlight${highlights.length === 1 ? '' : 's'}</span>
          </div>
          ${highlights.length ? highlights.map(h => {
            const m = agentMeta(h.actor);
            return `
              <div class="lc-reel-item">
                <div style="min-width:0;flex:1;">
                  <div style="display:flex;align-items:center;gap:7px;flex-wrap:wrap;">
                    <span class="pill green">${escHtml(h.badge)}</span>
                    <strong style="font-size:13.5px;">${escHtml(h.title)}</strong>
                  </div>
                  <div style="font-size:12px;color:var(--text-secondary);margin-top:4px;display:flex;gap:8px;flex-wrap:wrap;">
                    <span>${escHtml(m.name)}</span>
                    ${h.domain ? `<span>· ${escHtml(h.domain)}</span>` : ''}
                    ${h.pr_url ? `<a href="${escHtml(h.pr_url)}" target="_blank" rel="noopener">Open PR ↗</a>` : ''}
                  </div>
                </div>
                <span style="font-size:12px;color:var(--text-muted);white-space:nowrap;">${escHtml(fmtRelTime(h.timestamp))}</span>
              </div>
            `;
          }).join('') : `<div class="empty-box" style="padding:18px;">No deliveries recorded in the last 24 hours yet.</div>`}
        </div>
      `;
      return;
    }

    const idx = Math.min(Math.max(0, feat.deck.activeIndex), cards.length - 1);
    const card = cards[idx];
    const meta = agentMeta(card.agent_id);
    const pct = Math.round(((idx + 1) / cards.length) * 100);
    const hasPr = Boolean(card.pr_url || card.pr_number);

    slot.innerHTML = `
      <div class="lc-deck-topbar">
        <div class="lc-deck-counter">
          <span>Decision <strong>${idx + 1} of ${cards.length}</strong></span>
          <div class="lc-deck-progress-track"><div class="lc-deck-progress-fill" style="width:${pct}%"></div></div>
        </div>
        <div style="display:flex;align-items:center;gap:6px;">
          <button type="button" class="quiet-btn" ${idx === 0 ? 'disabled' : ''} onclick="window.lcStepDeck(-1)">← Prev</button>
          <button type="button" class="quiet-btn" ${idx >= cards.length - 1 ? 'disabled' : ''} onclick="window.lcStepDeck(1)">Next →</button>
        </div>
      </div>

      <article class="lc-deck-card">
        <div class="lc-deck-card-meta">
          <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
            <button type="button" class="lc-deck-agent-chip" onclick="selectAgent('${escHtml(meta.id)}')" title="Open ${escHtml(meta.name)} workspace">
              <span class="lc-deck-mini-avatar">${escHtml(meta.badge)}</span>
              <span>${escHtml(meta.name)}</span>
            </button>
            ${card.domain ? `<span class="pill neutral">${escHtml(card.domain)}</span>` : ''}
            <span class="pill amber">${escHtml(String(card.kind).replace(/_/g, ' ').toUpperCase())}</span>
          </div>
          <div style="display:flex;align-items:center;gap:8px;">
            ${card.age_label ? `<span style="font-size:12px;color:var(--text-muted);">⏱ ${escHtml(card.age_label)}</span>` : ''}
            ${card.pr_url ? `<a class="pill blue" href="${escHtml(card.pr_url)}" target="_blank" rel="noopener">${card.pr_number ? `PR #${escHtml(card.pr_number)} ↗` : 'Open PR ↗'}</a>` : ''}
          </div>
        </div>

        <h2 class="lc-deck-title">${escHtml(card.title)}</h2>

        <div class="lc-deck-box stuck">
          <div class="lc-deck-box-label">Why It Needs Your Call</div>
          <div class="lc-deck-box-body">${escHtml(card.why_stuck)}</div>
        </div>

        <div class="lc-deck-box recommend">
          <div class="lc-deck-box-label">Recommended Action</div>
          <div class="lc-deck-box-body">${escHtml(card.recommended_action)}</div>
        </div>

        ${card.diff_stat ? `<div class="mono-box" style="max-height:90px;">${escHtml(card.diff_stat)}</div>` : ''}

        ${feat.deck.redirectOpen ? `
          <form class="lc-deck-redirect-bar" onsubmit="window.lcSubmitDeckRedirect(event)">
            <span class="lc-kbd">R</span>
            <input
              type="text"
              id="lc-deck-redirect-input"
              class="lc-deck-redirect-input"
              placeholder="1-line course correction for ${escHtml(meta.name)} (Enter to send, Esc to cancel)…"
              value="${escHtml(feat.deck.redirectText)}"
              onkeydown="if(event.key==='Escape'){event.preventDefault();event.stopPropagation();window.lcToggleDeckRedirect(false);}"
            />
            <button type="submit" class="quiet-btn primary" ${feat.deck.acting ? 'disabled' : ''}>Send Redirect ↑</button>
            <button type="button" class="quiet-btn" onclick="window.lcToggleDeckRedirect(false)">Cancel</button>
          </form>
        ` : ''}

        <div class="lc-deck-actions">
          <button type="button" class="quiet-btn success" ${feat.deck.acting ? 'disabled' : ''} onclick="window.lcActDeck('approve')">
            <span class="lc-kbd">Y</span>
            <span>Approve / Retry</span>
          </button>
          <button type="button" class="quiet-btn danger" ${feat.deck.acting ? 'disabled' : ''} onclick="window.lcActDeck('reject')">
            <span class="lc-kbd">N</span>
            <span>Dismiss / Skip</span>
          </button>
          <button type="button" class="quiet-btn" ${feat.deck.acting ? 'disabled' : ''} onclick="window.lcToggleDeckRedirect(true)">
            <span class="lc-kbd">R</span>
            <span>Redirect…</span>
          </button>
          ${hasPr ? `
            <button type="button" class="quiet-btn primary" ${feat.deck.acting ? 'disabled' : ''} onclick="window.lcActDeck('merge')">
              <span class="lc-kbd">M</span>
              <span>Merge / Wake PR Shepherd</span>
            </button>
          ` : ''}
          ${card.has_worktree ? `
            <button type="button" class="lc-watch-live-btn" onclick="window.lcOpenSpectator('${escHtml(card.item_id)}')">👁 Watch Live</button>
          ` : ''}
        </div>
      </article>
    `;

    if (feat.deck.redirectOpen) {
      requestAnimationFrame(() => {
        document.getElementById('lc-deck-redirect-input')?.focus();
      });
    }
  }

  async function actOnDecisionCard(action, note = '') {
    const cards = feat.deck.cards;
    if (!cards.length || feat.deck.acting) return;
    const idx = Math.min(Math.max(0, feat.deck.activeIndex), cards.length - 1);
    const card = cards[idx];

    feat.deck.acting = true;
    renderDeckStage();
    try {
      const resp = await fetch('/api/decision-deck/act', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          item_id: card.item_id,
          card_id: card.item_id,
          kind: card.kind,
          agent_id: card.agent_id,
          action,
          note: note || undefined,
        }),
      });
      const payload = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(payload?.error?.message || `Decision action failed (${resp.status})`);
      } else {
        const labelMap = { approve: 'Approved', reject: 'Dismissed', redirect: 'Redirected', merge: 'Woke PR Shepherd' };
        toast(`${labelMap[action] || 'Updated'}: ${card.title}`);
        feat.deck.redirectOpen = false;
        feat.deck.redirectText = '';
        feat.deck.cards.splice(idx, 1);
        if (feat.deck.activeIndex >= feat.deck.cards.length) {
          feat.deck.activeIndex = Math.max(0, feat.deck.cards.length - 1);
        }
        if (feat.deck.cards.length === 0) {
          feat.deck.inboxZero = true;
        }
        if (typeof window.loadOverview === 'function') {
          window.loadOverview();
        }
        await fetchDecisionDeck();
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.deck.acting = false;
      window.renderSidebar();
      renderDeckStage();
    }
  }

  window.lcRefreshDeck = () => fetchDecisionDeck();
  window.lcStepDeck = (delta) => {
    const next = feat.deck.activeIndex + delta;
    if (next >= 0 && next < feat.deck.cards.length) {
      feat.deck.activeIndex = next;
      feat.deck.redirectOpen = false;
      renderDeckStage();
    }
  };
  window.lcToggleDeckRedirect = (open) => {
    feat.deck.redirectOpen = Boolean(open);
    if (!open) feat.deck.redirectText = '';
    renderDeckStage();
  };
  window.lcSubmitDeckRedirect = (e) => {
    if (e && e.preventDefault) e.preventDefault();
    const inp = document.getElementById('lc-deck-redirect-input');
    const val = (inp?.value || '').trim();
    if (!val) {
      toast('Enter a 1-line guidance note to redirect');
      inp?.focus();
      return;
    }
    feat.deck.redirectText = val;
    actOnDecisionCard('redirect', val);
  };
  window.lcActDeck = (action) => actOnDecisionCard(action, '');

  // ============================================================================
  // 4. SURFACE B — All-Hands War Room Roundtable (#stage-war-room)
  // ============================================================================
  function normalizeWarRoomPayload(data) {
    let source = data || {};
    const sessions = Array.isArray(data?.sessions) ? data.sessions : (Array.isArray(data?.roundtables) ? data.roundtables : []);
    if (!data?.messages && !data?.turns && !data?.transcript && sessions.length > 0) {
      source = sessions[0];
    }

    const rawMsgs = Array.isArray(source.messages)
      ? source.messages
      : (Array.isArray(source.turns) ? source.turns : (Array.isArray(source.transcript) ? source.transcript : (Array.isArray(source.debate) ? source.debate : [])));

    const messages = rawMsgs.map((m, idx) => ({
      id: m.msg_id || m.id || `wm-${idx}`,
      sender_id: m.sender_id || m.agent_id || m.speaker || m.actor || 'CEO',
      role: m.role || m.title || '',
      stance: m.stance || m.tag || '',
      body: m.body || m.message || m.content || m.text || '',
      created_at: m.created_at || m.timestamp || '',
    }));

    const planRaw = source.proposed_plan || source.action_plan || source.plan || data?.proposed_plan || data?.action_plan || null;
    const rawTasks = Array.isArray(planRaw)
      ? planRaw
      : (Array.isArray(planRaw?.tasks)
        ? planRaw.tasks
        : (Array.isArray(source.tasks) ? source.tasks : (Array.isArray(source.proposed_tasks) ? source.proposed_tasks : [])));

    const tasks = rawTasks.map((t, idx) => ({
      id: t.task_id || t.id || `plan-task-${idx}`,
      title: t.title || 'Action item',
      owner_agent: t.owner_agent || t.agent_id || t.owner || 'CEO',
      domain: t.domain || t.repo || 'lastcorp',
      summary: t.summary || t.description || '',
      validation_signal: t.validation_signal || t.signal || 'CI green and live verification passed',
      work_kind: t.work_kind || 'feature',
      selected: t.selected !== false,
    }));

    return {
      sessionId: source.session_id || source.roundtable_id || source.id || '',
      topic: source.topic || source.prompt || '',
      messages,
      planId: planRaw?.plan_id || planRaw?.id || source.session_id || '',
      planHeadline: planRaw?.headline || planRaw?.summary || '',
      tasks,
      sessions,
    };
  }

  async function openWarRoomStage(force = false) {
    renderWarRoomParticipants();
    renderWarRoomFeed();
    if (!feat.warRoom.loaded || force) {
      await fetchWarRoomState();
    }
  }

  async function fetchWarRoomState() {
    if (feat.warRoom.loading) return;
    feat.warRoom.loading = true;
    renderWarRoomFeed();
    try {
      const resp = await fetch('/api/war-room');
      if (resp.ok) {
        const data = await resp.json();
        const norm = normalizeWarRoomPayload(data);
        feat.warRoom.sessionId = norm.sessionId;
        feat.warRoom.topic = norm.topic;
        feat.warRoom.messages = norm.messages;
        feat.warRoom.planId = norm.planId;
        feat.warRoom.planHeadline = norm.planHeadline;
        feat.warRoom.tasks = norm.tasks;
        feat.warRoom.sessions = norm.sessions;
        feat.warRoom.loaded = true;
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.warRoom.loading = false;
      renderWarRoomParticipants();
      renderWarRoomFeed();
    }
  }

  function allAvailableRosterIds() {
    const agents = appUi().overview?.agents || [];
    if (agents.length) {
      return agents.map(a => a.agent_id || a.AgentID).filter(Boolean);
    }
    return ['CEO', 'CTO', 'COO', 'LastDBGuardian', 'AppEcosystemGuardian', 'WebsiteGuardian', 'ObservabilityGuardian', 'LastCorpGuardian'];
  }

  function renderWarRoomParticipants() {
    const bar = document.getElementById('lc-war-participants');
    if (!bar) return;
    const ids = allAvailableRosterIds();
    const auto = feat.warRoom.autoPick;

    bar.innerHTML = `
      <span style="font-size:11.5px;font-weight:700;color:var(--text-muted);margin-right:4px;">ROUNDTABLE:</span>
      <button type="button" class="lc-part-chip ${auto ? 'active' : ''}" onclick="window.lcToggleWarAutoPick()">
        ✨ Auto-pick relevant Guardians
      </button>
      ${ids.map(id => {
        const m = agentMeta(id);
        const selected = !auto && feat.warRoom.selectedAgents.includes(id);
        const col = roleAccentColor(id);
        return `
          <button type="button" class="lc-part-chip ${selected ? 'active' : ''}" onclick="window.lcToggleWarAgent('${escHtml(id)}')">
            <span class="lc-part-dot" style="background:${col};"></span>
            <span>${escHtml(m.name)}</span>
          </button>
        `;
      }).join('')}
    `;
  }

  function renderWarRoomFeed() {
    const feed = document.getElementById('lc-war-feed');
    const scrollBox = document.getElementById('lc-war-scroll');
    if (!feed) return;

    if (feat.warRoom.loading && !feat.warRoom.loaded && !feat.warRoom.messages.length) {
      feed.innerHTML = `<div class="empty-box">Opening the All-Hands War Room…</div>`;
      return;
    }

    const msgs = feat.warRoom.messages;
    const tasks = feat.warRoom.tasks;

    if (!msgs.length && !tasks.length && !feat.warRoom.discussing) {
      feed.innerHTML = `
        <div class="chat-welcome">
          <div style="font-size:32px;">🎙️</div>
          <h3>Convene an All-Hands Roundtable</h3>
          <p>Bring CEO, CTO, COO, and Domain Guardians into one room to debate architectural tradeoffs consecutively and synthesize a ready-to-dispatch multi-PR plan.</p>
          <div class="starter-Row">
            <button type="button" class="starter-chip" onclick="window.lcSendWarPrompt('Debate top blockers & split a 3-PR plan')">Debate top blockers &amp; split a 3-PR plan</button>
            <button type="button" class="starter-chip" onclick="window.lcSendWarPrompt('What is missing to promote our Alpha projects to Beta?')">What&#39;s missing to promote Alpha → Beta?</button>
          </div>
        </div>
      `;
      return;
    }

    const msgHtml = msgs.map(m => {
      const isFounder = m.sender_id === 'FOUNDER';
      const meta = isFounder ? { name: 'You (Founder)', badge: 'YOU', role: 'Founder' } : agentMeta(m.sender_id);
      const color = isFounder ? 'var(--accent)' : roleAccentColor(m.sender_id);
      return `
        <div class="lc-war-msg ${isFounder ? 'from-founder' : ''}">
          <div class="lc-war-avatar" style="border-color:${color};color:${color};">${escHtml(meta.badge)}</div>
          <div class="lc-war-bubble-wrap">
            <div class="lc-war-speaker-row">
              <span class="lc-war-speaker-name" style="color:${color};">${escHtml(meta.name)}</span>
              ${!isFounder ? `<span style="color:var(--text-muted);">· ${escHtml(m.role || meta.role)}</span>` : ''}
              ${m.stance ? `<span class="pill neutral" style="font-size:10.5px;padding:1px 7px;">${escHtml(m.stance)}</span>` : ''}
              ${m.created_at ? `<span style="color:var(--text-muted);">· ${escHtml(fmtRelTime(m.created_at))}</span>` : ''}
            </div>
            <div class="lc-war-bubble">${fmtMd(m.body)}</div>
          </div>
        </div>
      `;
    }).join('');

    let thinkingHtml = '';
    if (feat.warRoom.discussing) {
      const elapsed = Math.max(0, Math.floor((Date.now() - feat.warRoom.discussStartedAt) / 1000));
      thinkingHtml = `
        <div class="lc-war-msg">
          <div class="lc-war-avatar" style="border-color:var(--accent);color:var(--accent);">🎙️</div>
          <div class="thinking-bubble">
            <span class="thinking-dots"><span></span><span></span><span></span></span>
            <span id="lc-war-thinking-lbl">Roundtable debating tradeoffs &amp; drafting action plan… ${elapsed}s</span>
          </div>
        </div>
      `;
    }

    let planHtml = '';
    if (tasks.length > 0) {
      const selectedCount = tasks.filter(t => t.selected).length;
      planHtml = `
        <div class="lc-plan-card">
          <div class="lc-plan-head">
            <div>
              <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
                <span class="pill blue">PROPOSED ACTION PLAN</span>
                <strong style="font-size:15px;">Proposed Roundtable Action Plan (${selectedCount}/${tasks.length} selected)</strong>
              </div>
              ${feat.warRoom.planHeadline ? `<div style="font-size:12.5px;color:var(--text-secondary);margin-top:4px;">${escHtml(feat.warRoom.planHeadline)}</div>` : ''}
            </div>
            <button
              type="button"
              class="quiet-btn primary"
              style="padding:8px 15px;font-size:13px;"
              ${selectedCount === 0 || feat.warRoom.approving ? 'disabled' : ''}
              onclick="window.lcApproveWarPlan()"
            >
              ${feat.warRoom.approving ? 'Dispatching…' : `Approve & Dispatch Selected Tasks (${selectedCount})`}
            </button>
          </div>
          <div class="card-list">
            ${tasks.map((t, idx) => {
              const ownerMeta = agentMeta(t.owner_agent);
              const col = roleAccentColor(t.owner_agent);
              return `
                <label class="lc-plan-task-row">
                  <input type="checkbox" ${t.selected ? 'checked' : ''} onchange="window.lcToggleWarTask(${idx}, this.checked)" />
                  <div style="min-width:0;flex:1;">
                    <div style="display:flex;align-items:center;gap:7px;flex-wrap:wrap;">
                      <strong style="font-size:13.5px;color:var(--text);">${escHtml(t.title)}</strong>
                      <span class="pill neutral" style="border-color:${col};color:${col};">${escHtml(ownerMeta.name)}</span>
                      ${t.domain ? `<span class="pill neutral">${escHtml(t.domain)}</span>` : ''}
                    </div>
                    ${t.summary ? `<div style="font-size:12.5px;color:var(--text-secondary);margin-top:4px;">${escHtml(t.summary)}</div>` : ''}
                    <div style="font-size:11.5px;color:var(--text-muted);margin-top:5px;">
                      Verification signal: <code>${escHtml(t.validation_signal)}</code>
                    </div>
                  </div>
                </label>
              `;
            }).join('')}
          </div>
        </div>
      `;
    }

    feed.innerHTML = msgHtml + thinkingHtml + planHtml;
    if (scrollBox) {
      requestAnimationFrame(() => {
        scrollBox.scrollTop = scrollBox.scrollHeight;
      });
    }
  }

  async function submitWarDiscuss(text) {
    const clean = String(text || '').trim();
    if (!clean || feat.warRoom.discussing) return;

    feat.warRoom.messages.push({
      id: `founder-${Date.now()}`,
      sender_id: 'FOUNDER',
      role: 'Founder',
      body: clean,
      created_at: new Date().toISOString(),
    });
    feat.warRoom.discussing = true;
    feat.warRoom.discussStartedAt = Date.now();
    const sendBtn = document.getElementById('lc-war-send-btn');
    if (sendBtn) sendBtn.disabled = true;

    clearInterval(feat.warRoom.discussTicker);
    feat.warRoom.discussTicker = setInterval(() => {
      const lbl = document.getElementById('lc-war-thinking-lbl');
      if (lbl) {
        const s = Math.max(0, Math.floor((Date.now() - feat.warRoom.discussStartedAt) / 1000));
        lbl.textContent = `Roundtable debating tradeoffs & drafting action plan… ${s}s`;
      }
    }, 1000);

    renderWarRoomFeed();

    try {
      const participants = feat.warRoom.autoPick ? [] : feat.warRoom.selectedAgents;
      const resp = await fetch('/api/war-room/discuss', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          topic: clean,
          prompt: clean,
          message: clean,
          auto_pick: feat.warRoom.autoPick,
          participants,
          session_id: feat.warRoom.sessionId || undefined,
          use_llm: appUi().useDeepLlm !== false,
        }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `War Room debate failed (${resp.status})`);
      } else {
        const norm = normalizeWarRoomPayload(data);
        if (norm.messages.length > 0) {
          feat.warRoom.messages = norm.messages;
        }
        feat.warRoom.sessionId = norm.sessionId || feat.warRoom.sessionId;
        feat.warRoom.planId = norm.planId;
        feat.warRoom.planHeadline = norm.planHeadline;
        feat.warRoom.tasks = norm.tasks;
        feat.warRoom.loaded = true;
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      clearInterval(feat.warRoom.discussTicker);
      feat.warRoom.discussTicker = null;
      feat.warRoom.discussing = false;
      if (sendBtn) sendBtn.disabled = false;
      renderWarRoomFeed();
    }
  }

  async function approveWarPlan() {
    const selected = feat.warRoom.tasks.filter(t => t.selected);
    if (!selected.length || feat.warRoom.approving) return;
    feat.warRoom.approving = true;
    renderWarRoomFeed();

    try {
      const resp = await fetch('/api/war-room/approve-plan', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          session_id: feat.warRoom.sessionId || undefined,
          plan_id: feat.warRoom.planId || undefined,
          tasks: selected,
          task_ids: selected.map(t => t.id),
          auto_execute: true,
        }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `Plan dispatch failed (${resp.status})`);
      } else {
        toast(`Dispatched ${selected.length} roundtable task(s) to Guardians`);
        feat.warRoom.tasks = feat.warRoom.tasks.filter(t => !t.selected);
        if (typeof window.loadOverview === 'function') {
          window.loadOverview();
        }
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.warRoom.approving = false;
      renderWarRoomFeed();
    }
  }

  window.lcRefreshWarRoom = () => fetchWarRoomState();
  window.lcToggleWarAutoPick = () => {
    feat.warRoom.autoPick = !feat.warRoom.autoPick;
    renderWarRoomParticipants();
  };
  window.lcToggleWarAgent = (agentId) => {
    feat.warRoom.autoPick = false;
    const list = feat.warRoom.selectedAgents;
    const idx = list.indexOf(agentId);
    if (idx >= 0) {
      if (list.length > 1) list.splice(idx, 1);
    } else {
      list.push(agentId);
    }
    renderWarRoomParticipants();
  };
  window.lcSendWarPrompt = (text) => {
    const inp = document.getElementById('lc-war-input');
    if (inp) {
      inp.value = '';
      inp.style.height = 'auto';
    }
    submitWarDiscuss(text);
  };
  window.lcSubmitWarDiscuss = (e) => {
    if (e && e.preventDefault) e.preventDefault();
    const inp = document.getElementById('lc-war-input');
    const val = (inp?.value || '').trim();
    if (!val) return;
    inp.value = '';
    inp.style.height = 'auto';
    submitWarDiscuss(val);
  };
  window.lcToggleWarTask = (idx, checked) => {
    if (feat.warRoom.tasks[idx]) {
      feat.warRoom.tasks[idx].selected = Boolean(checked);
      renderWarRoomFeed();
    }
  };
  window.lcApproveWarPlan = () => approveWarPlan();

  // ============================================================================
  // 5. SURFACE C — Live "Company Floor" Studio Pulse Map (#stage-floor)
  // ============================================================================
  function normalizeFloorStatus(raw) {
    const s = String(raw || 'monitoring').toLowerCase();
    if (s.includes('cod') || s === 'executing' || s === 'working') return 'coding';
    if (s.includes('ci') || s === 'pr_open' || s.includes('watch')) return 'watching_ci';
    if (s.includes('founder') || s.includes('need') || s.includes('attention') || s.includes('stuck')) return 'needs_founder';
    if (s === 'paused') return 'paused';
    return 'monitoring';
  }

  function normalizeFloorPayload(data) {
    const rawStations = Array.isArray(data?.stations)
      ? data.stations
      : (Array.isArray(data?.agents) ? data.agents : (Array.isArray(data?.desks) ? data.desks : []));

    const stations = rawStations.map(st => {
      const status = normalizeFloorStatus(st.status || st.floor_status || st.posture);
      const add = st.lines_added ?? st.additions ?? null;
      const del = st.lines_deleted ?? st.deletions ?? null;
      return {
        agent_id: st.agent_id || st.id || 'Agent',
        status,
        task_title: st.current_task || st.task_title || st.headline || st.activity || st.last_signal_summary || 'Monitoring domain signals & contracts',
        item_id: st.item_id || st.active_item_id || st.work_item_id || '',
        domain: st.domain || st.repo || '',
        lines_added: add,
        lines_deleted: del,
        diff_stat: st.diff_stat || '',
        has_worktree: Boolean(st.has_worktree || st.spectator_available || st.worktree_path || status === 'coding'),
        pr_url: st.pr_url || '',
        pr_number: st.pr_number || '',
        updated_at: st.updated_at || st.last_heartbeat || '',
      };
    });

    const rawArcs = Array.isArray(data?.collaboration_arcs)
      ? data.collaboration_arcs
      : (Array.isArray(data?.arcs) ? data.arcs : (Array.isArray(data?.handoffs) ? data.handoffs : []));

    const arcs = rawArcs.map(a => ({
      from: a.from_agent || a.sender_id || a.from || 'CEO',
      to: a.to_agent || a.recipient_id || a.to || 'CTO',
      kind: a.kind || a.action_type || a.label || 'handoff',
      verdict: a.verdict || '',
      summary: a.summary || a.subject || a.message || '',
      timestamp: a.timestamp || a.created_at || '',
    }));

    const summary = data?.summary || data || {};
    const activeCoders = summary.active_coders ?? stations.filter(s => s.status === 'coding').length;
    const watchingCi = summary.watching_ci ?? stations.filter(s => s.status === 'watching_ci').length;
    const needsFounder = summary.needs_founder ?? summary.needs_you ?? stations.filter(s => s.status === 'needs_founder').length;
    const monitoring = summary.monitoring ?? summary.calm_monitoring ?? stations.filter(s => s.status === 'monitoring').length;

    return { activeCoders, watchingCi, needsFounder, monitoring, stations, arcs };
  }

  async function openFloorStage(force = false) {
    renderFloorStage();
    if (!feat.floor.loaded || force) {
      await fetchCompanyFloor();
    }
  }

  async function fetchCompanyFloor() {
    if (feat.floor.loading) return;
    feat.floor.loading = true;
    renderFloorStage();
    try {
      const resp = await fetch('/api/company-floor');
      if (resp.ok) {
        const data = await resp.json();
        const norm = normalizeFloorPayload(data);
        Object.assign(feat.floor, norm, { loaded: true });
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.floor.loading = false;
      window.renderSidebar();
      renderFloorStage();
    }
  }

  function buildArcsSvg(stations, arcs) {
    const nodes = (stations.length ? stations.map(s => s.agent_id) : allAvailableRosterIds()).slice(0, 9);
    if (nodes.length < 2) return '';
    const w = 880;
    const h = 74;
    const step = (w - 100) / Math.max(1, nodes.length - 1);
    const coords = {};
    nodes.forEach((id, i) => {
      coords[id] = { x: Math.round(50 + i * step), y: 52 };
    });

    const drawnPairs = arcs.slice(0, 8).map((a) => {
      const p1 = coords[a.from];
      const p2 = coords[a.to];
      if (!p1 || !p2 || a.from === a.to) return '';
      const midX = (p1.x + p2.x) / 2;
      const dist = Math.abs(p2.x - p1.x);
      const peakY = Math.max(8, 44 - Math.min(34, dist * 0.1));
      const stroke = a.verdict === 'approved' || a.kind.includes('approv') ? 'var(--success)' : 'var(--accent)';
      return `<path class="lc-arc-flow-line" d="M ${p1.x} ${p1.y - 8} Q ${midX} ${peakY} ${p2.x} ${p2.y - 8}" fill="none" stroke="${stroke}" stroke-width="1.8" opacity="0.85" />`;
    }).join('');

    const nodeCircles = nodes.map(id => {
      const pt = coords[id];
      const m = agentMeta(id);
      const col = roleAccentColor(id);
      return `
        <g transform="translate(${pt.x}, ${pt.y})" style="cursor:pointer;" onclick="selectAgent('${escHtml(id)}')">
          <circle r="11" fill="var(--surface-elevated)" stroke="${col}" stroke-width="1.8"></circle>
          <text text-anchor="middle" dy="3.5" fill="var(--text)" font-size="8.5" font-weight="700">${escHtml(m.badge)}</text>
        </g>
      `;
    }).join('');

    return `
      <div class="lc-arcs-svg-wrap">
        <svg viewBox="0 0 ${w} ${h}" preserveAspectRatio="xMidYMid meet" aria-label="Inter-Agent Collaboration Arcs">
          ${drawnPairs}
          ${nodeCircles}
        </svg>
      </div>
    `;
  }

  function renderFloorStage() {
    const slot = document.getElementById('lc-floor-body');
    const watchHeaderBtn = document.getElementById('lc-floor-watch-btn');
    if (watchHeaderBtn) {
      const n = feat.floor.activeCoders;
      watchHeaderBtn.hidden = !(n > 0);
      if (n > 0) watchHeaderBtn.textContent = `👁 Watch Live Coding (${n})`;
    }
    if (!slot) return;

    if (feat.floor.loading && !feat.floor.loaded) {
      slot.innerHTML = `<div class="empty-box">Scanning live Company Floor stations…</div>`;
      return;
    }

    const stations = feat.floor.stations;
    const arcs = feat.floor.arcs;

    const statusBadgeFor = (st) => {
      if (st.status === 'coding') return { cls: 'green', text: '● CODING LIVE' };
      if (st.status === 'watching_ci') return { cls: 'blue', text: st.pr_number ? `PR #${st.pr_number} IN CI` : 'WATCHING CI' };
      if (st.status === 'needs_founder') return { cls: 'amber', text: '✋ NEEDS YOU' };
      if (st.status === 'paused') return { cls: 'neutral', text: 'PAUSED' };
      return { cls: 'neutral', text: 'MONITORING' };
    };

    slot.innerHTML = `
      <div class="lc-floor-pulse-bar">
        <div class="lc-pulse-metric ${feat.floor.activeCoders > 0 ? 'is-coding' : ''}">
          <div>
            <div class="stat-label">Active Coders</div>
            <div class="stat-value" style="color:${feat.floor.activeCoders > 0 ? 'var(--success)' : 'var(--text)'};">${feat.floor.activeCoders}</div>
          </div>
          ${feat.floor.activeCoders > 0 ? `<button type="button" class="lc-watch-live-btn" onclick="window.lcOpenSpectator()">👁 Watch</button>` : `<span class="lc-live-coding-dot"></span>`}
        </div>
        <div class="lc-pulse-metric">
          <div>
            <div class="stat-label">Watching CI</div>
            <div class="stat-value" style="color:var(--accent);">${feat.floor.watchingCi}</div>
          </div>
          <span style="font-size:18px;">🔄</span>
        </div>
        <div class="lc-pulse-metric ${feat.floor.needsFounder > 0 ? 'is-attention' : ''}">
          <div>
            <div class="stat-label">Needs You</div>
            <div class="stat-value" style="color:${feat.floor.needsFounder > 0 ? 'var(--warning)' : 'var(--text)'};">${feat.floor.needsFounder}</div>
          </div>
          ${feat.floor.needsFounder > 0 ? `<button type="button" class="quiet-btn" onclick="switchStage('deck')">Deck →</button>` : `<span style="font-size:18px;">☕</span>`}
        </div>
        <div class="lc-pulse-metric">
          <div>
            <div class="stat-label">Calm Monitoring</div>
            <div class="stat-value">${feat.floor.monitoring}</div>
          </div>
          <span style="font-size:18px;">🛡️</span>
        </div>
      </div>

      <div class="lc-arcs-panel">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;">
          <div>
            <div class="section-title" style="margin-bottom:2px;">Live Collaboration Arcs</div>
            <div class="section-desc" style="margin-bottom:0;">Recent inter-agent consultations, CTO contract sign-offs &amp; domain handoffs</div>
          </div>
          <span class="pill neutral">${arcs.length} recent handoff${arcs.length === 1 ? '' : 's'}</span>
        </div>
        ${buildArcsSvg(stations, arcs)}
        ${arcs.length ? `
          <div class="lc-arcs-chips">
            ${arcs.slice(0, 8).map(a => {
              const fromMeta = agentMeta(a.from);
              const toMeta = agentMeta(a.to);
              const sym = (a.verdict === 'approved' || String(a.kind).toLowerCase().includes('approv') || a.to === 'CTO' || a.from === 'CTO') ? '✓' : '➔';
              return `
                <div class="lc-arc-chip" title="${escHtml(a.summary)}">
                  <strong style="color:var(--text);">${escHtml(fromMeta.name)}</strong>
                  <span style="color:var(--accent);font-weight:700;">${sym}</span>
                  <strong style="color:var(--text);">${escHtml(toMeta.name)}</strong>
                  ${a.summary ? `<span style="color:var(--text-muted);max-width:220px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap;">· ${escHtml(a.summary)}</span>` : ''}
                </div>
              `;
            }).join('')}
          </div>
        ` : `<div style="font-size:12px;color:var(--text-muted);">No inter-agent handoffs recorded in the current window.</div>`}
      </div>

      <div class="lc-floor-grid">
        ${stations.map(st => {
          const m = agentMeta(st.agent_id);
          const badge = statusBadgeFor(st);
          const hasDiffNums = st.lines_added !== null || st.lines_deleted !== null;
          const avatarState = st.status === 'coding' || st.status === 'watching_ci'
            ? 'working'
            : (st.status === 'needs_founder' ? 'attention' : (st.status === 'paused' ? 'paused' : 'calm'));
          const avHtml = typeof window.avatarMarkup === 'function'
            ? window.avatarMarkup(st.agent_id, avatarState, false)
            : `<div class="avatar"><span>${escHtml(m.badge)}</span></div>`;

          return `
            <article class="lc-station-card status-${escHtml(st.status)}" onclick="window.lcClickStation('${escHtml(st.agent_id)}', '${escHtml(st.status)}', '${escHtml(st.item_id)}')">
              <div class="lc-station-top">
                <div class="lc-station-ident">
                  ${avHtml}
                  <div style="min-width:0;">
                    <div style="font-size:13.5px;font-weight:700;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;">${escHtml(m.name)}</div>
                    <div style="font-size:11.5px;color:var(--text-muted);white-space:nowrap;overflow:hidden;text-overflow:ellipsis;">${escHtml(m.role)}</div>
                  </div>
                </div>
                <span class="pill ${badge.cls}">${escHtml(badge.text)}</span>
              </div>

              <div class="lc-station-task">${escHtml(st.task_title)}</div>

              <div class="lc-station-foot" onclick="event.stopPropagation()">
                <div style="display:flex;align-items:center;gap:6px;flex-wrap:wrap;">
                  ${st.domain ? `<span class="pill neutral" style="font-size:11px;">${escHtml(st.domain)}</span>` : ''}
                  ${hasDiffNums ? `
                    <span class="lc-diff-stat-pill">
                      <span class="lc-diff-add">+${escHtml(st.lines_added ?? 0)}</span>
                      <span>/</span>
                      <span class="lc-diff-del">-${escHtml(st.lines_deleted ?? 0)}</span>
                    </span>
                  ` : (st.diff_stat ? `<span class="lc-diff-stat-pill">${escHtml(st.diff_stat)}</span>` : '')}
                </div>
                <div style="display:flex;align-items:center;gap:6px;">
                  ${st.pr_url ? `<a class="mini-btn" href="${escHtml(st.pr_url)}" target="_blank" rel="noopener">PR ↗</a>` : ''}
                  ${(st.status === 'coding' || st.has_worktree) ? `
                    <button type="button" class="lc-watch-live-btn" onclick="window.lcOpenSpectator('${escHtml(st.item_id)}')">👁 Watch Live</button>
                  ` : `
                    <button type="button" class="mini-btn" onclick="selectAgent('${escHtml(st.agent_id)}')">Open →</button>
                  `}
                </div>
              </div>
            </article>
          `;
        }).join('')}
      </div>
    `;
  }

  window.lcRefreshFloor = () => fetchCompanyFloor();
  window.lcClickStation = (agentId, status, itemId) => {
    if (status === 'coding' && itemId) {
      openSpectator(itemId);
      return;
    }
    if (typeof window.selectAgent === 'function') {
      window.selectAgent(agentId);
    }
  };

  // ============================================================================
  // 6. SURFACE D — Arena: Scorecards, Bake-Off & Chaos Dogfood (#stage-arena)
  // ============================================================================
  function openArenaStage() {
    syncArenaTabButtons();
    loadActiveArenaSubtab(false);
  }

  function syncArenaTabButtons() {
    for (const btn of document.querySelectorAll('[data-arena-tab]')) {
      btn.classList.toggle('active', btn.getAttribute('data-arena-tab') === feat.arena.tab);
    }
  }

  function loadActiveArenaSubtab(force = false) {
    renderArenaStage();
    if (feat.arena.tab === 'scorecards') {
      if (!feat.arena.scorecards.loaded || force) fetchScorecards();
    } else if (feat.arena.tab === 'bakeoff') {
      if (!feat.arena.bakeoff.loaded || force) fetchBakeoffs();
      syncBakeoffPollTimer();
    } else if (feat.arena.tab === 'chaos') {
      if (!feat.arena.chaos.loaded || force) fetchChaosState();
    }
  }

  window.lcSwitchArenaTab = (tab) => {
    feat.arena.tab = tab;
    syncArenaTabButtons();
    syncBakeoffPollTimer();
    loadActiveArenaSubtab(false);
  };

  // --- Subtab D1: Guardian Scorecards ---
  function normalizeScorecardsPayload(data) {
    const raw = Array.isArray(data?.scorecards)
      ? data.scorecards
      : (Array.isArray(data?.guardians) ? data.guardians : (Array.isArray(data?.leaderboard) ? data.leaderboard : (Array.isArray(data) ? data : [])));

    const items = raw.map(g => {
      const awardsRaw = Array.isArray(g.awards) ? g.awards : (Array.isArray(g.badges) ? g.badges : []);
      const awards = awardsRaw.map(a => (typeof a === 'string' ? a : `${a.icon || '🏅'} ${a.title || a.label || a.name || ''}`.trim()));
      const xp = Number(g.xp ?? g.experience_points ?? 0);
      return {
        agent_id: g.agent_id || g.id || 'Guardian',
        rank_title: g.rank_title || g.rank || g.title || 'Domain Guardian',
        xp,
        next_rank_xp: Number(g.next_rank_xp ?? (Math.ceil((xp + 100) / 500) * 500)),
        streak_7d: g.streak_7d ?? g.merged_7d ?? g.seven_day_streak ?? 0,
        total_shipped: g.total_shipped ?? g.merged_total ?? g.prs_merged ?? 0,
        first_try_green_pct: g.first_try_green_pct ?? g.first_try_green_rate ?? 100,
        defects_assassinated: g.defects_assassinated ?? g.bugs_closed ?? g.defects_closed ?? 0,
        avg_diff_lines: g.avg_diff_lines ?? g.avg_lines_changed ?? 0,
        awards,
      };
    });

    items.sort((a, b) => (b.xp - a.xp) || (b.total_shipped - a.total_shipped));
    return { items, summary: data?.summary || {} };
  }

  async function ensureScorecardsCached() {
    const ageMs = Date.now() - feat.arena.scorecards.fetchedAt;
    if (feat.arena.scorecards.loaded && ageMs < 30000) return;
    await fetchScorecards();
  }

  async function fetchScorecards() {
    if (feat.arena.scorecards.loading) return;
    feat.arena.scorecards.loading = true;
    if (appUi().stageMode === 'arena' && feat.arena.tab === 'scorecards') renderArenaStage();
    try {
      const resp = await fetch('/api/scorecards');
      if (resp.ok) {
        const data = await resp.json();
        const norm = normalizeScorecardsPayload(data);
        feat.arena.scorecards.items = norm.items;
        feat.arena.scorecards.summary = norm.summary;
        feat.arena.scorecards.loaded = true;
        feat.arena.scorecards.fetchedAt = Date.now();
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.arena.scorecards.loading = false;
      renderCareerStrip();
      if (appUi().stageMode === 'arena' && feat.arena.tab === 'scorecards') renderArenaStage();
    }
  }

  // --- Subtab D2: Two-Approach Bake-Off ---
  function normalizeBakeoffArm(arm, fallbackKey) {
    const a = arm || {};
    return {
      key: a.variant || a.arm || a.id || fallbackKey,
      strategy: a.strategy || a.approach || a.label || `Strategy ${fallbackKey}`,
      status: a.status || 'queued',
      cto_score: a.cto_score ?? a.score ?? null,
      cto_notes: a.cto_notes || a.rationale || '',
      lines_added: a.lines_added ?? a.additions ?? 0,
      lines_deleted: a.lines_deleted ?? a.deletions ?? 0,
      diff_stat: a.diff_stat || '',
      gate_passed: typeof a.gate_passed === 'boolean' ? a.gate_passed : (a.ci_green ?? null),
      elapsed_ms: a.elapsed_ms ?? a.duration_ms ?? null,
      diff_excerpt: a.diff_excerpt || a.diff || a.patch_excerpt || '',
      item_id: a.item_id || a.work_item_id || '',
      pr_url: a.pr_url || '',
    };
  }

  function normalizeBakeoffsPayload(data) {
    const raw = Array.isArray(data?.bakeoffs)
      ? data.bakeoffs
      : (Array.isArray(data?.races) ? data.races : (Array.isArray(data?.items) ? data.items : (Array.isArray(data) ? data : [])));

    return raw.map(b => {
      const armsArr = Array.isArray(b.arms) ? b.arms : (Array.isArray(b.variants) ? b.variants : []);
      const armA = normalizeBakeoffArm(b.arm_a || b.variant_a || b.approach_a || armsArr[0], 'A');
      const armB = normalizeBakeoffArm(b.arm_b || b.variant_b || b.approach_b || armsArr[1], 'B');
      return {
        id: b.bakeoff_id || b.id || '',
        title: b.title || 'Two-Approach Bake-Off',
        domain: b.domain || b.repo || '',
        prompt: b.prompt || b.summary || '',
        status: b.status || 'running',
        winner: b.winner || b.picked_variant || '',
        pr_url: b.pr_url || '',
        created_at: b.created_at || b.started_at || '',
        armA,
        armB,
      };
    });
  }

  function hasRunningBakeoff() {
    return feat.arena.bakeoff.items.some(b => String(b.status).toLowerCase() === 'running');
  }

  function syncBakeoffPollTimer() {
    const shouldPoll =
      appUi().stageMode === 'arena' &&
      feat.arena.tab === 'bakeoff' &&
      hasRunningBakeoff();

    if (shouldPoll && !feat.arena.bakeoff.pollTimer) {
      feat.arena.bakeoff.pollTimer = setInterval(() => {
        if (document.visibilityState === 'visible' && appUi().stageMode === 'arena' && feat.arena.tab === 'bakeoff') {
          fetchBakeoffs(true);
        }
      }, 5000);
    } else if (!shouldPoll && feat.arena.bakeoff.pollTimer) {
      clearInterval(feat.arena.bakeoff.pollTimer);
      feat.arena.bakeoff.pollTimer = null;
    }
  }

  async function fetchBakeoffs(silent = false) {
    if (feat.arena.bakeoff.loading) return;
    feat.arena.bakeoff.loading = true;
    if (!silent && appUi().stageMode === 'arena' && feat.arena.tab === 'bakeoff') renderArenaStage();
    try {
      const resp = await fetch('/api/bakeoff');
      if (resp.ok) {
        const data = await resp.json();
        feat.arena.bakeoff.items = normalizeBakeoffsPayload(data);
        feat.arena.bakeoff.loaded = true;
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.arena.bakeoff.loading = false;
      syncBakeoffPollTimer();
      if (appUi().stageMode === 'arena' && feat.arena.tab === 'bakeoff') renderArenaStage();
    }
  }

  async function startBakeoff(e) {
    if (e && e.preventDefault) e.preventDefault();
    if (feat.arena.bakeoff.starting) return;
    const title = (document.getElementById('lc-bo-title')?.value || '').trim();
    const domain = (document.getElementById('lc-bo-domain')?.value || '').trim();
    const prompt = (document.getElementById('lc-bo-prompt')?.value || '').trim();
    const strategyA = (document.getElementById('lc-bo-strat-a')?.value || '').trim();
    const strategyB = (document.getElementById('lc-bo-strat-b')?.value || '').trim();
    if (!title || !prompt) {
      toast('Provide a title and task prompt to start a Bake-Off');
      return;
    }

    feat.arena.bakeoff.starting = true;
    renderArenaStage();
    try {
      const resp = await fetch('/api/bakeoff/start', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          title,
          domain: domain || 'lastcorp',
          prompt,
          summary: prompt,
          strategy_a: strategyA || 'Surgical minimal-diff patch preserving existing abstractions',
          strategy_b: strategyB || 'Clean modular refactor with explicit state boundaries',
          approach_a: strategyA || 'Surgical minimal-diff patch preserving existing abstractions',
          approach_b: strategyB || 'Clean modular refactor with explicit state boundaries',
        }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `Bake-Off start failed (${resp.status})`);
      } else {
        toast(`Launched 2-worktree Bake-Off: ${title}`);
        await fetchBakeoffs();
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.arena.bakeoff.starting = false;
      renderArenaStage();
    }
  }

  async function pickBakeoffWinner(bakeoffId, variantKey) {
    if (!bakeoffId || feat.arena.bakeoff.pickingId) return;
    feat.arena.bakeoff.pickingId = `${bakeoffId}:${variantKey}`;
    renderArenaStage();
    try {
      const resp = await fetch(`/api/bakeoff/${encodeURIComponent(bakeoffId)}/pick`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          variant: variantKey,
          winner: variantKey,
          choice: variantKey,
          arm: variantKey,
        }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `Failed to ship winner (${resp.status})`);
      } else {
        toast(`Picked Approach ${variantKey} & dispatched PR!`);
        await fetchBakeoffs();
        if (typeof window.loadOverview === 'function') window.loadOverview();
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.arena.bakeoff.pickingId = '';
      renderArenaStage();
    }
  }

  // --- Subtab D3: Break My App (Chaos Dogfood) ---
  function normalizeChaosPayload(data) {
    const targetsRaw = Array.isArray(data?.targets) ? data.targets : [];
    const targets = targetsRaw.map(t => (typeof t === 'string' ? { id: t, label: t } : { id: t.id || t.slug || t.target || 'lastcorp', label: t.label || t.name || t.id || 'lastcorp' }));
    const latest = data?.latest_run || data?.report || data || {};
    const probesRaw = Array.isArray(latest.probes)
      ? latest.probes
      : (Array.isArray(latest.results) ? latest.results : (Array.isArray(latest.checks) ? latest.checks : []));

    const probes = probesRaw.map((p, idx) => {
      const passed = typeof p.passed === 'boolean' ? p.passed : (String(p.status || p.verdict || 'pass').toLowerCase().startsWith('pass') || p.status === 'ok');
      return {
        id: p.probe_id || p.id || `probe-${idx}`,
        name: p.name || p.title || p.probe || `Probe #${idx + 1}`,
        category: p.category || p.vector || 'adversarial',
        passed,
        elapsed_ms: p.elapsed_ms ?? p.duration_ms ?? null,
        details: p.details || p.summary || p.output || p.evidence || '',
      };
    });

    const summary = (probes.length || latest.checked_at || latest.ran_at)
      ? {
          target: latest.target || feat.arena.chaos.selectedTarget,
          passed_count: latest.passed_count ?? probes.filter(p => p.passed).length,
          failed_count: latest.failed_count ?? probes.filter(p => !p.passed).length,
          elapsed_ms: latest.elapsed_ms ?? latest.total_ms ?? null,
          ran_at: latest.ran_at || latest.checked_at || '',
          resilience_score: latest.resilience_score ?? (probes.length ? Math.round((probes.filter(p => p.passed).length / probes.length) * 100) : null),
        }
      : null;

    return { targets, probes, summary };
  }

  async function fetchChaosState() {
    if (feat.arena.chaos.loading) return;
    feat.arena.chaos.loading = true;
    if (appUi().stageMode === 'arena' && feat.arena.tab === 'chaos') renderArenaStage();
    try {
      const resp = await fetch('/api/chaos-dogfood');
      if (resp.ok) {
        const data = await resp.json();
        const norm = normalizeChaosPayload(data);
        feat.arena.chaos.targets = norm.targets;
        feat.arena.chaos.probes = norm.probes;
        feat.arena.chaos.summary = norm.summary;
        if (norm.targets.length && !norm.targets.some(t => t.id === feat.arena.chaos.selectedTarget)) {
          feat.arena.chaos.selectedTarget = norm.targets[0].id;
        }
        feat.arena.chaos.loaded = true;
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.arena.chaos.loading = false;
      if (appUi().stageMode === 'arena' && feat.arena.tab === 'chaos') renderArenaStage();
    }
  }

  async function runChaosSprint() {
    if (feat.arena.chaos.running) return;
    const sel = document.getElementById('lc-chaos-target-select');
    if (sel && sel.value) feat.arena.chaos.selectedTarget = sel.value;

    feat.arena.chaos.running = true;
    renderArenaStage();
    try {
      const resp = await fetch('/api/chaos-dogfood/run', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ target: feat.arena.chaos.selectedTarget }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `Chaos sprint failed (${resp.status})`);
      } else {
        const norm = normalizeChaosPayload(data);
        if (norm.probes.length || norm.summary) {
          feat.arena.chaos.probes = norm.probes;
          feat.arena.chaos.summary = norm.summary;
        } else {
          await fetchChaosState();
        }
        toast(`Chaos sprint finished on ${feat.arena.chaos.selectedTarget}`);
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.arena.chaos.running = false;
      renderArenaStage();
    }
  }

  function renderArenaStage() {
    const slot = document.getElementById('lc-arena-body');
    if (!slot) return;

    if (feat.arena.tab === 'scorecards') {
      if (feat.arena.scorecards.loading && !feat.arena.scorecards.loaded) {
        slot.innerHTML = `<div class="empty-box">Loading Guardian Scorecards &amp; Career Streaks…</div>`;
        return;
      }
      const items = feat.arena.scorecards.items;
      slot.innerHTML = `
        <div class="filter-bar">
          <div>
            <div style="font-size:15px;font-weight:700;">🏆 Guardian Career Leaderboard</div>
            <div style="font-size:12.5px;color:var(--text-secondary);">Real engineering velocity, surgical diff discipline, first-try CI green rates &amp; unlocked awards</div>
          </div>
          <button type="button" class="quiet-btn" onclick="window.lcRefreshScorecards()">Refresh Stats</button>
        </div>
        ${items.length ? `
          <div class="lc-scorecards-grid">
            ${items.map((g, idx) => {
              const m = agentMeta(g.agent_id);
              const xpPct = Math.min(100, Math.max(8, Math.round((g.xp / Math.max(1, g.next_rank_xp)) * 100)));
              const medal = idx === 0 ? '🥇' : (idx === 1 ? '🥈' : (idx === 2 ? '🥉' : `#${idx + 1}`));
              return `
                <article class="lc-scorecard ${idx === 0 ? 'rank-1' : ''}">
                  <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;">
                    <div style="display:flex;align-items:center;gap:10px;min-width:0;cursor:pointer;" onclick="selectAgent('${escHtml(g.agent_id)}')">
                      <div class="avatar"><span>${escHtml(m.badge)}</span></div>
                      <div style="min-width:0;">
                        <div style="font-size:14px;font-weight:700;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;">${escHtml(m.name)}</div>
                        <div style="font-size:12px;color:var(--accent);font-weight:600;">${escHtml(g.rank_title)}</div>
                      </div>
                    </div>
                    <span class="pill ${idx === 0 ? 'amber' : 'neutral'}">${escHtml(medal)} · ${escHtml(g.xp)} XP</span>
                  </div>

                  <div>
                    <div class="lc-xp-bar-track"><div class="lc-xp-bar-fill" style="width:${xpPct}%"></div></div>
                  </div>

                  <div class="lc-score-metrics">
                    <div class="lc-score-cell">
                      <div class="lc-score-cell-lbl">7d Streak</div>
                      <div class="lc-score-cell-val" style="color:var(--success);">🔥 ${escHtml(g.streak_7d)}</div>
                    </div>
                    <div class="lc-score-cell">
                      <div class="lc-score-cell-lbl">Total Shipped</div>
                      <div class="lc-score-cell-val">${escHtml(g.total_shipped)}</div>
                    </div>
                    <div class="lc-score-cell">
                      <div class="lc-score-cell-lbl">1st-Try Green</div>
                      <div class="lc-score-cell-val" style="color:var(--accent);">${escHtml(Math.round(Number(g.first_try_green_pct) || 0))}%</div>
                    </div>
                    <div class="lc-score-cell">
                      <div class="lc-score-cell-lbl">Defects Closed</div>
                      <div class="lc-score-cell-val">🗡️ ${escHtml(g.defects_assassinated)}</div>
                    </div>
                    <div class="lc-score-cell" style="grid-column: span 2;">
                      <div class="lc-score-cell-lbl">Avg Diff Lines</div>
                      <div class="lc-score-cell-val">🪶 ${escHtml(Math.round(Number(g.avg_diff_lines) || 0))} lines</div>
                    </div>
                  </div>

                  <div style="display:flex;flex-wrap:wrap;gap:5px;">
                    ${g.awards.length ? g.awards.map(a => `<span class="lc-award-pill">${escHtml(a)}</span>`).join('') : `<span style="font-size:11.5px;color:var(--text-muted);">Ship PRs to unlock career awards</span>`}
                  </div>
                </article>
              `;
            }).join('')}
          </div>
        ` : `<div class="empty-box">No Guardian scorecard records computed yet.</div>`}
      `;
      return;
    }

    if (feat.arena.tab === 'bakeoff') {
      const races = feat.arena.bakeoff.items;
      const renderArm = (bakeoff, arm, label) => {
        const isWinner = bakeoff.winner && String(bakeoff.winner).toUpperCase() === String(arm.key).toUpperCase();
        const gateHtml = arm.gate_passed === true
          ? `<span class="pill green">✓ Gate Passed</span>`
          : (arm.gate_passed === false ? `<span class="pill red">✕ Gate Failed</span>` : `<span class="pill neutral">${escHtml(arm.status)}</span>`);
        const elapsedTxt = arm.elapsed_ms ? `${(Number(arm.elapsed_ms) / 1000).toFixed(1)}s` : '—';
        const canPick = !bakeoff.winner && String(bakeoff.status).toLowerCase() !== 'running';
        const isPicking = feat.arena.bakeoff.pickingId === `${bakeoff.id}:${arm.key}`;

        return `
          <div class="lc-bakeoff-arm ${isWinner ? 'is-winner' : ''}">
            <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;">
              <div style="display:flex;align-items:center;gap:7px;">
                <span class="pill ${isWinner ? 'green' : 'blue'}">Approach ${escHtml(label)}</span>
                ${isWinner ? `<span class="pill green">🏆 WINNER</span>` : ''}
              </div>
              <div style="display:flex;align-items:center;gap:6px;">
                ${arm.cto_score !== null ? `<span class="pill amber">CTO Score: ${escHtml(arm.cto_score)}</span>` : ''}
                ${gateHtml}
              </div>
            </div>

            <div style="font-size:13px;font-weight:600;color:var(--text);">${escHtml(arm.strategy)}</div>
            ${arm.cto_notes ? `<div style="font-size:12px;color:var(--text-secondary);">${escHtml(arm.cto_notes)}</div>` : ''}

            <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;font-size:12px;color:var(--text-muted);">
              <span class="lc-diff-stat-pill">
                <span class="lc-diff-add">+${escHtml(arm.lines_added)}</span>
                <span>/</span>
                <span class="lc-diff-del">-${escHtml(arm.lines_deleted)}</span>
              </span>
              <span>⏱ ${escHtml(elapsedTxt)}</span>
            </div>

            ${arm.diff_excerpt ? `
              <details style="font-size:12px;">
                <summary style="cursor:pointer;color:var(--accent);font-weight:600;">Inspect Diff Excerpt</summary>
                <div style="margin-top:8px;max-height:210px;overflow-y:auto;" class="thin-scroll">
                  ${renderColoredDiffHtml(arm.diff_excerpt)}
                </div>
              </details>
            ` : ''}

            <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;margin-top:auto;padding-top:4px;">
              ${arm.item_id ? `<button type="button" class="lc-watch-live-btn" onclick="window.lcOpenSpectator('${escHtml(arm.item_id)}')">👁 Watch Live</button>` : '<span></span>'}
              ${arm.pr_url ? `<a class="quiet-btn" href="${escHtml(arm.pr_url)}" target="_blank" rel="noopener">Open PR ↗</a>` : ''}
              ${canPick ? `
                <button type="button" class="quiet-btn primary" ${feat.arena.bakeoff.pickingId ? 'disabled' : ''} onclick="window.lcPickBakeoff('${escHtml(bakeoff.id)}', '${escHtml(arm.key)}')">
                  ${isPicking ? 'Shipping…' : `🏆 Pick Winner & Ship PR`}
                </button>
              ` : ''}
            </div>
          </div>
        `;
      };

      slot.innerHTML = `
        <form class="section-card" onsubmit="window.lcStartBakeoff(event)">
          <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;margin-bottom:10px;">
            <div>
              <div class="section-title" style="margin-bottom:2px;">⚔️ Launch Parallel Two-Approach Bake-Off</div>
              <div class="section-desc" style="margin-bottom:0;">Race two isolated worktrees with competing implementation strategies, let CTO score both diffs, and ship the winner</div>
            </div>
            <button type="button" class="quiet-btn" onclick="window.lcRefreshBakeoffs()">Refresh</button>
          </div>
          <div style="display:grid;grid-template-columns:2fr 1fr;gap:10px;margin-bottom:10px;">
            <div class="form-field">
              <label for="lc-bo-title">Race Title</label>
              <input id="lc-bo-title" class="form-input" required placeholder="e.g. Eliminate redundant index hydration on status command" />
            </div>
            <div class="form-field">
              <label for="lc-bo-domain">Target Domain / Repo</label>
              <input id="lc-bo-domain" class="form-input" value="lastcorp" placeholder="lastcorp" />
            </div>
          </div>
          <div class="form-field" style="margin-bottom:10px;">
            <label for="lc-bo-prompt">Shared Engineering Goal &amp; Verification Signal</label>
            <textarea id="lc-bo-prompt" class="form-textarea" style="min-height:64px;" required placeholder="Describe the exact behavior, invariants, and live check both worktrees must satisfy…"></textarea>
          </div>
          <div style="display:grid;grid-template-columns:1fr 1fr;gap:10px;margin-bottom:12px;">
            <div class="form-field">
              <label for="lc-bo-strat-a">Strategy A</label>
              <input id="lc-bo-strat-a" class="form-input" value="Surgical minimal-diff patch reusing existing helpers" />
            </div>
            <div class="form-field">
              <label for="lc-bo-strat-b">Strategy B</label>
              <input id="lc-bo-strat-b" class="form-input" value="Clean modular state refactor with explicit types" />
            </div>
          </div>
          <div style="display:flex;justify-content:flex-end;">
            <button type="submit" class="quiet-btn primary" ${feat.arena.bakeoff.starting ? 'disabled' : ''}>
              ${feat.arena.bakeoff.starting ? 'Launching 2 Worktrees…' : '⚔️ Start 2-Worktree Bake-Off'}
            </button>
          </div>
        </form>

        ${races.length ? races.map(b => `
          <article class="lc-bakeoff-card">
            <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;">
              <div>
                <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
                  <span class="pill ${b.winner ? 'green' : (b.status === 'running' ? 'blue' : 'amber')}">${escHtml(String(b.status).toUpperCase())}</span>
                  <strong style="font-size:15px;">${escHtml(b.title)}</strong>
                  ${b.domain ? `<span class="pill neutral">${escHtml(b.domain)}</span>` : ''}
                </div>
                ${b.prompt ? `<div style="font-size:12.5px;color:var(--text-secondary);margin-top:4px;">${escHtml(b.prompt)}</div>` : ''}
              </div>
              <div style="display:flex;align-items:center;gap:8px;">
                ${b.pr_url ? `<a class="quiet-btn success" href="${escHtml(b.pr_url)}" target="_blank" rel="noopener">Shipped PR ↗</a>` : ''}
                ${b.created_at ? `<span style="font-size:12px;color:var(--text-muted);">${escHtml(fmtRelTime(b.created_at))}</span>` : ''}
              </div>
            </div>
            <div class="lc-bakeoff-arms">
              ${renderArm(b, b.armA, 'A')}
              ${renderArm(b, b.armB, 'B')}
            </div>
          </article>
        `).join('') : `<div class="empty-box">No Bake-Off races yet — launch one above to pit two strategies head-to-head.</div>`}
      `;
      return;
    }

    // Subtab D3: Chaos Dogfood
    const targets = feat.arena.chaos.targets.length
      ? feat.arena.chaos.targets
      : [
          { id: 'lastcorp', label: 'LastCorp Studio & API' },
          { id: 'all', label: 'All Installed Ecosystem Apps' },
        ];
    const sum = feat.arena.chaos.summary;
    const probes = feat.arena.chaos.probes;

    slot.innerHTML = `
      <div class="section-card">
        <div style="display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap;">
          <div>
            <div class="section-title" style="margin-bottom:2px;">💥 Break My App — Adversarial Chaos Dogfood Sprint</div>
            <div class="section-desc" style="margin-bottom:0;">Fires bounded malformed-input, boundary-viewport, theme-contrast, and API-edge probes against live local targets</div>
          </div>
          <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
            <select id="lc-chaos-target-select" class="form-select" style="width:auto;min-width:200px;" onchange="window.lcSetChaosTarget(this.value)">
              ${targets.map(t => `<option value="${escHtml(t.id)}" ${t.id === feat.arena.chaos.selectedTarget ? 'selected' : ''}>${escHtml(t.label)}</option>`).join('')}
            </select>
            <button type="button" class="quiet-btn danger" style="padding:8px 14px;" ${feat.arena.chaos.running ? 'disabled' : ''} onclick="window.lcRunChaosSprint()">
              ${feat.arena.chaos.running ? 'Unleashing Probes…' : '💥 Unleash Chaos Sprint'}
            </button>
          </div>
        </div>
      </div>

      ${sum ? `
        <div class="stat-grid">
          <div class="stat-card">
            <div class="stat-label">Probes Passed</div>
            <div class="stat-value" style="color:var(--success);">${escHtml(sum.passed_count)}</div>
            <div class="stat-sub">Target: ${escHtml(sum.target)}</div>
          </div>
          <div class="stat-card">
            <div class="stat-label">Failures Caught</div>
            <div class="stat-value" style="color:${sum.failed_count > 0 ? 'var(--danger)' : 'var(--text)'};">${escHtml(sum.failed_count)}</div>
            <div class="stat-sub">${sum.failed_count > 0 ? 'Actionable findings' : 'Zero regressions'}</div>
          </div>
          <div class="stat-card">
            <div class="stat-label">Resilience Score</div>
            <div class="stat-value" style="color:var(--accent);">${sum.resilience_score !== null ? `${escHtml(sum.resilience_score)}%` : '—'}</div>
            <div class="stat-sub">Bounded local checks</div>
          </div>
          <div class="stat-card">
            <div class="stat-label">Sprint Timing</div>
            <div class="stat-value">${sum.elapsed_ms !== null ? `${escHtml(sum.elapsed_ms)}ms` : '—'}</div>
            <div class="stat-sub">${escHtml(fmtRelTime(sum.ran_at))}</div>
          </div>
        </div>
      ` : ''}

      ${probes.length ? `
        <div class="lc-chaos-probes">
          ${probes.map(p => `
            <article class="lc-chaos-probe-card ${p.passed ? 'is-pass' : 'is-fail'}">
              <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;">
                <span class="pill ${p.passed ? 'green' : 'red'}">${p.passed ? '✓ PASS' : '✕ FAIL'}</span>
                <span style="font-size:11.5px;color:var(--text-muted);">${p.elapsed_ms !== null ? `${escHtml(p.elapsed_ms)}ms` : ''} · ${escHtml(p.category)}</span>
              </div>
              <div style="font-size:13.5px;font-weight:700;">${escHtml(p.name)}</div>
              ${p.details ? `<div style="font-size:12px;color:var(--text-secondary);word-break:break-word;">${escHtml(p.details)}</div>` : ''}
            </article>
          `).join('')}
        </div>
      ` : `<div class="empty-box">Select a target and click &ldquo;💥 Unleash Chaos Sprint&rdquo; to run live adversarial probes.</div>`}
    `;
  }

  window.lcRefreshScorecards = () => fetchScorecards();
  window.lcRefreshBakeoffs = () => fetchBakeoffs();
  window.lcStartBakeoff = (e) => startBakeoff(e);
  window.lcPickBakeoff = (id, variant) => pickBakeoffWinner(id, variant);
  window.lcSetChaosTarget = (val) => { feat.arena.chaos.selectedTarget = val; };
  window.lcRunChaosSprint = () => runChaosSprint();

  // ============================================================================
  // 7. CONTEXTUAL E — Over-the-Shoulder Live Worktree Spectator (#spectator-drawer)
  // ============================================================================
  function renderColoredDiffHtml(rawDiff, filterFile = '') {
    const text = String(rawDiff || '');
    if (!text.trim()) {
      return `<div class="empty-box" style="margin:12px 0;">Worktree is clean or awaiting next edit write…</div>`;
    }
    const lines = text.split('\n');
    const out = [];
    let includeSection = !filterFile;

    for (const line of lines) {
      if (line.startsWith('diff --git ')) {
        if (filterFile) {
          includeSection = line.includes(filterFile);
        }
        if (includeSection) {
          out.push(`<div class="lc-diff-line hdr">${escHtml(line)}</div>`);
        }
        continue;
      }
      if (!includeSection) continue;

      if (line.startsWith('@@')) {
        out.push(`<div class="lc-diff-line hunk">${escHtml(line)}</div>`);
      } else if (line.startsWith('+++') || line.startsWith('---') || line.startsWith('index ')) {
        out.push(`<div class="lc-diff-line ctx" style="opacity:0.75;">${escHtml(line)}</div>`);
      } else if (line.startsWith('+')) {
        out.push(`<div class="lc-diff-line add">${escHtml(line)}</div>`);
      } else if (line.startsWith('-')) {
        out.push(`<div class="lc-diff-line del">${escHtml(line)}</div>`);
      } else {
        out.push(`<div class="lc-diff-line ctx">${escHtml(line)}</div>`);
      }
    }

    if (!out.length) {
      return `<div class="empty-box">No diff lines match <code>${escHtml(filterFile)}</code>.</div>`;
    }
    return `<div class="lc-diff-block">${out.join('')}</div>`;
  }

  function normalizeSpectatorSessions(data) {
    const raw = Array.isArray(data?.sessions)
      ? data.sessions
      : (Array.isArray(data?.worktrees) ? data.worktrees : (Array.isArray(data?.items) ? data.items : (Array.isArray(data) ? data : [])));
    return raw.map(s => ({
      item_id: s.item_id || s.work_item_id || s.id || '',
      title: s.title || s.item_id || 'Worktree Session',
      agent_id: s.agent_id || s.owner_agent || 'Guardian',
      stage: s.exec_stage || s.stage || s.work_status || 'coding',
      domain: s.domain || '',
      lines_added: s.lines_added ?? s.additions ?? 0,
      lines_deleted: s.lines_deleted ?? s.deletions ?? 0,
    })).filter(s => s.item_id);
  }

  function normalizeSpectatorDetail(data, fallbackId) {
    const d = data || {};
    const rawFiles = Array.isArray(d.files) ? d.files : (Array.isArray(d.changed_files) ? d.changed_files : []);
    const files = rawFiles.map(f => {
      if (typeof f === 'string') return { path: f, status: 'modified', additions: null, deletions: null };
      return {
        path: f.path || f.file || f.name || '',
        status: String(f.status || f.change_type || 'modified').toLowerCase(),
        additions: f.additions ?? f.lines_added ?? null,
        deletions: f.deletions ?? f.lines_deleted ?? null,
      };
    }).filter(f => f.path);

    return {
      item_id: d.item_id || fallbackId,
      title: d.title || d.item_id || fallbackId,
      agent_id: d.agent_id || d.owner_agent || 'Guardian',
      stage: d.exec_stage || d.stage || d.work_status || 'worktree_coding',
      diff: d.diff || d.git_diff || d.patch || '',
      diff_stat: d.diff_stat || '',
      last_note: d.last_note || d.signal_output || d.last_error || '',
      files,
    };
  }

  async function ensureSpectatorSessionsCached() {
    if (Date.now() - feat.spectator.fetchedListAt < 20000) return;
    await fetchSpectatorList();
  }

  async function fetchSpectatorList() {
    if (feat.spectator.loadingList) return;
    feat.spectator.loadingList = true;
    try {
      const resp = await fetch('/api/spectator');
      if (resp.ok) {
        const data = await resp.json();
        feat.spectator.sessions = normalizeSpectatorSessions(data);
        feat.spectator.fetchedListAt = Date.now();
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.spectator.loadingList = false;
      if (appUi().stageMode === 'agent' && appUi().agentTab === 'work') {
        injectWorkPanelSpectatorButtons();
      }
    }
  }

  async function fetchSpectatorDetail(itemId) {
    if (!itemId || feat.spectator.loadingDetail) return;
    feat.spectator.loadingDetail = true;
    try {
      const resp = await fetch(`/api/spectator/${encodeURIComponent(itemId)}`);
      if (resp.ok) {
        const data = await resp.json();
        feat.spectator.detail = normalizeSpectatorDetail(data, itemId);
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.spectator.loadingDetail = false;
      if (feat.spectator.open) renderSpectatorDrawer();
    }
  }

  async function openSpectator(itemId = '') {
    feat.spectator.open = true;
    feat.spectator.selectedFile = '';
    const backdrop = document.getElementById('spectator-backdrop');
    if (backdrop) backdrop.hidden = false;

    renderSpectatorDrawer();
    await fetchSpectatorList();

    let targetId = itemId;
    if (!targetId) {
      if (feat.spectator.sessions.length > 0) {
        targetId = feat.spectator.sessions[0].item_id;
      } else {
        const executing = (appUi().overview?.work_items || []).find(w => !w.finished && w.work_status === 'executing');
        if (executing) targetId = executing.item_id;
      }
    }
    feat.spectator.activeItemId = targetId || '';
    if (feat.spectator.activeItemId) {
      await fetchSpectatorDetail(feat.spectator.activeItemId);
    } else {
      feat.spectator.detail = null;
      renderSpectatorDrawer();
    }

    // Auto-refresh every 5s ONLY while #spectator-drawer is open!
    clearInterval(feat.spectator.pollTimer);
    feat.spectator.pollTimer = setInterval(() => {
      if (!feat.spectator.open || document.getElementById('spectator-backdrop')?.hidden) {
        clearInterval(feat.spectator.pollTimer);
        feat.spectator.pollTimer = null;
        return;
      }
      if (document.visibilityState === 'visible' && feat.spectator.activeItemId) {
        fetchSpectatorDetail(feat.spectator.activeItemId);
      }
    }, 5000);
  }

  function closeSpectator() {
    feat.spectator.open = false;
    clearInterval(feat.spectator.pollTimer);
    feat.spectator.pollTimer = null;
    const backdrop = document.getElementById('spectator-backdrop');
    if (backdrop) backdrop.hidden = true;
  }

  function renderSpectatorDrawer() {
    const picker = document.getElementById('lc-spec-session-picker');
    const titleEl = document.getElementById('lc-spec-title');
    const stagePill = document.getElementById('lc-spec-stage-pill');
    const filesEl = document.getElementById('lc-spec-files');
    const diffEl = document.getElementById('lc-spec-diff');
    if (!filesEl || !diffEl) return;

    const sessions = feat.spectator.sessions;
    if (picker) {
      if (sessions.length > 0) {
        picker.hidden = false;
        picker.innerHTML = sessions.map(s => {
          const m = agentMeta(s.agent_id);
          const sel = s.item_id === feat.spectator.activeItemId ? 'selected' : '';
          return `<option value="${escHtml(s.item_id)}" ${sel}>${escHtml(m.name)} · ${escHtml(s.title.slice(0, 34))}</option>`;
        }).join('');
      } else {
        picker.hidden = true;
      }
    }

    if (!feat.spectator.activeItemId) {
      if (titleEl) titleEl.textContent = 'Over-the-Shoulder Live Spectator';
      if (stagePill) stagePill.textContent = 'idle';
      filesEl.innerHTML = `<div style="font-size:12px;color:var(--text-muted);padding:8px;">No active worktrees</div>`;
      diffEl.innerHTML = `<div class="empty-box">No coding worktrees are actively executing right now. Dispatch a task or start a 2-Worktree Bake-Off to watch live diffs stream in.</div>`;
      return;
    }

    const d = feat.spectator.detail;
    if (!d) {
      filesEl.innerHTML = `<div style="font-size:12px;color:var(--text-muted);padding:8px;">Loading files…</div>`;
      diffEl.innerHTML = `<div class="empty-box">Reading live worktree diff for <code>${escHtml(feat.spectator.activeItemId)}</code>…</div>`;
      return;
    }

    const m = agentMeta(d.agent_id);
    if (titleEl) titleEl.textContent = `${m.name} — ${d.title}`;
    if (stagePill) stagePill.textContent = d.stage;

    const statusTag = (st) => {
      if (st.startsWith('a') || st === 'untracked' || st === 'new') return { cls: 'add', ch: 'A' };
      if (st.startsWith('d')) return { cls: 'del', ch: 'D' };
      return { cls: 'mod', ch: 'M' };
    };

    filesEl.innerHTML = `
      <button type="button" class="lc-spec-file-btn ${!feat.spectator.selectedFile ? 'active' : ''}" onclick="window.lcFilterSpectatorFile('')">
        <span style="font-weight:600;">All Changed Files (${d.files.length})</span>
      </button>
      ${d.files.map(f => {
        const tag = statusTag(f.status);
        const active = feat.spectator.selectedFile === f.path;
        return `
          <button type="button" class="lc-spec-file-btn ${active ? 'active' : ''}" onclick="window.lcFilterSpectatorFile('${escHtml(f.path)}')" title="${escHtml(f.path)}">
            <span class="lc-spec-status-tag ${tag.cls}">${tag.ch}</span>
            <span class="lc-spec-file-path">${escHtml(f.path)}</span>
            ${(f.additions !== null || f.deletions !== null) ? `
              <span style="font-size:10.5px;font-family:monospace;flex-shrink:0;">
                <span class="lc-diff-add">+${escHtml(f.additions ?? 0)}</span>/<span class="lc-diff-del">-${escHtml(f.deletions ?? 0)}</span>
              </span>
            ` : ''}
          </button>
        `;
      }).join('')}
    `;

    diffEl.innerHTML = `
      ${d.last_note ? `<div class="mono-box" style="margin-bottom:10px;max-height:80px;">${escHtml(d.last_note)}</div>` : ''}
      ${renderColoredDiffHtml(d.diff, feat.spectator.selectedFile)}
    `;
  }

  async function submitSpectatorNudge(e, restart = false) {
    if (e && e.preventDefault) e.preventDefault();
    const itemId = feat.spectator.activeItemId;
    const inp = document.getElementById('lc-spec-nudge-input');
    const text = (inp?.value || '').trim();
    if (!itemId) {
      toast('No active worktree session selected');
      return;
    }
    if (!text) {
      toast('Enter a course-correction note first');
      inp?.focus();
      return;
    }
    if (feat.spectator.nudging) return;
    feat.spectator.nudging = true;

    try {
      const resp = await fetch(`/api/spectator/${encodeURIComponent(itemId)}/nudge`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          nudge: text,
          message: text,
          note: text,
          restart: Boolean(restart),
        }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `Nudge failed (${resp.status})`);
      } else {
        inp.value = '';
        toast(restart ? 'Sent nudge & restarted worker turn' : 'Course-correction nudge delivered to worker');
        await fetchSpectatorDetail(itemId);
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.spectator.nudging = false;
    }
  }

  function injectWorkPanelSpectatorButtons() {
    const workPanel = document.getElementById('agent-panel-work');
    if (!workPanel) return;

    // 1. Add compact "👁 Watch Live (N)" button into the right side of #agent-panel-work .filter-bar
    const filterBarRight = workPanel.querySelector('.filter-bar > div:last-child');
    const activeIds = new Set(feat.spectator.sessions.map(s => s.item_id));
    for (const w of (appUi().overview?.work_items || [])) {
      if (!w.finished && w.work_status === 'executing') activeIds.add(w.item_id);
    }

    let headerWatchBtn = document.getElementById('lc-work-watch-live-btn');
    if (filterBarRight) {
      if (activeIds.size > 0) {
        if (!headerWatchBtn) {
          headerWatchBtn = document.createElement('button');
          headerWatchBtn.type = 'button';
          headerWatchBtn.id = 'lc-work-watch-live-btn';
          headerWatchBtn.className = 'lc-watch-live-btn';
          headerWatchBtn.onclick = () => openSpectator('');
          filterBarRight.prepend(headerWatchBtn);
        }
        headerWatchBtn.textContent = `👁 Watch Live (${activeIds.size})`;
      } else if (headerWatchBtn) {
        headerWatchBtn.remove();
      }
    }

    // 2. Inject "👁 Watch Live" pill button onto matching executing / worktree item cards
    const cards = workPanel.querySelectorAll('#agent-work-list .item-card');
    cards.forEach(cardEl => {
      if (cardEl.querySelector('.lc-card-spectate-btn')) return;
      const headAttr = cardEl.querySelector('.item-card-head')?.getAttribute('onclick') || '';
      const match = headAttr.match(/toggleExpandCard\('wi-([^']+)'\)/);
      if (!match) return;
      const itemId = match[1];
      const workObj = (appUi().overview?.work_items || []).find(w => w.item_id === itemId);
      const isLiveOrHasDiff =
        activeIds.has(itemId) ||
        workObj?.work_status === 'executing' ||
        Boolean(workObj?.worker_run?.worktree_path) ||
        Boolean(workObj?.worker_run?.diff_stat && !workObj?.finished);
      if (!isLiveOrHasDiff) return;

      let actionsBox = cardEl.querySelector('.item-card-actions');
      if (!actionsBox) {
        const rightCol = cardEl.querySelector('.item-card-right');
        if (!rightCol) return;
        actionsBox = document.createElement('div');
        actionsBox.className = 'item-card-actions';
        actionsBox.onclick = (ev) => ev.stopPropagation();
        rightCol.appendChild(actionsBox);
      }
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'lc-watch-live-btn lc-card-spectate-btn';
      btn.textContent = '👁 Watch Live';
      btn.onclick = (ev) => {
        ev.stopPropagation();
        openSpectator(itemId);
      };
      actionsBox.prepend(btn);
    });
  }

  window.lcOpenSpectator = (itemId = '') => openSpectator(itemId);
  window.lcCloseSpectator = () => closeSpectator();
  window.lcRefreshSpectatorNow = () => {
    fetchSpectatorList();
    if (feat.spectator.activeItemId) fetchSpectatorDetail(feat.spectator.activeItemId);
  };
  window.lcSelectSpectatorSession = (itemId) => {
    feat.spectator.activeItemId = itemId;
    feat.spectator.selectedFile = '';
    feat.spectator.detail = null;
    renderSpectatorDrawer();
    fetchSpectatorDetail(itemId);
  };
  window.lcFilterSpectatorFile = (path) => {
    feat.spectator.selectedFile = path;
    renderSpectatorDrawer();
  };
  window.lcSubmitSpectatorNudge = (e, restart) => submitSpectatorNudge(e, restart);

  // ============================================================================
  // 8. CONTEXTUAL F — Promotion Punchlist & Auto-Website Launch (#stage-projects)
  // ============================================================================
  function computeNextStage(current) {
    const c = String(current || 'alpha').toLowerCase();
    if (c === 'idea' || c === 'draft' || c === 'spike') return 'alpha';
    if (c === 'alpha' || c === 'experimental') return 'beta';
    if (c === 'beta') return 'public';
    return '';
  }

  function normalizeReadinessPayload(data) {
    const rawProjects = Array.isArray(data?.projects)
      ? data.projects
      : (Array.isArray(data?.items) ? data.items : (Array.isArray(data) ? data : []));

    const projects = rawProjects.map(p => {
      const currentStatus = p.current_status || p.status || p.stage || 'alpha';
      const nextStatus = p.next_status ?? computeNextStage(currentStatus);
      const rawChecks = Array.isArray(p.checks) ? p.checks : (Array.isArray(p.punchlist) ? p.punchlist : []);
      const checks = rawChecks.map(c => ({
        label: c.label || c.name || c.title || c.id || 'Check',
        passed: Boolean(c.passed ?? c.ok ?? (c.status === 'pass' || c.status === 'ok')),
        detail: c.detail || c.summary || '',
      }));
      const pct = Number(
        p.readiness_pct ??
        p.score_pct ??
        p.readiness_score ??
        (checks.length ? Math.round((checks.filter(c => c.passed).length / checks.length) * 100) : 0)
      );
      return {
        slug: p.slug || p.id || '',
        yard: p.yard || 'main',
        name: p.name || p.title || p.slug || 'Project',
        current_status: currentStatus,
        next_status: nextStatus,
        readiness_pct: Math.min(100, Math.max(0, Math.round(pct))),
        checks,
        can_promote: typeof p.can_promote === 'boolean' ? p.can_promote : Boolean(nextStatus),
        domain: p.domain || p.repo || p.slug || '',
      };
    }).filter(p => p.slug);

    return {
      cliName: data?.cli_name || data?.register_cli || '',
      projects,
    };
  }

  async function loadLaunchReadiness(force = false) {
    if (feat.readiness.loading) return;
    if (feat.readiness.loaded && !force) {
      renderLaunchReadiness();
      return;
    }
    feat.readiness.loading = true;
    renderLaunchReadiness();
    try {
      const resp = await fetch(READINESS_API);
      if (resp.ok) {
        const data = await resp.json();
        const norm = normalizeReadinessPayload(data);
        feat.readiness.cliName = norm.cliName;
        feat.readiness.projects = norm.projects;
        feat.readiness.loaded = true;
      }
    } catch (_) {
      // Quiet fallback
    } finally {
      feat.readiness.loading = false;
      renderLaunchReadiness();
    }
  }

  async function promoteProjectStage(slug, yard, nextStatus) {
    if (!slug || !nextStatus || feat.readiness.promotingSlug) return;
    feat.readiness.promotingSlug = slug;
    renderLaunchReadiness();
    try {
      const resp = await fetch(`${READINESS_API}/${encodeURIComponent(slug)}/promote`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          yard: yard || 'main',
          target_status: nextStatus,
          next_status: nextStatus,
        }),
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        toast(data?.error?.message || `Promotion failed (${resp.status})`);
      } else {
        const isPublic = String(nextStatus).toLowerCase() === 'public';
        toast(
          isPublic
            ? `Promoted ${slug} to Public & dispatched WebsiteGuardian launch PR!`
            : `Promoted ${slug} to ${nextStatus}`
        );
        await loadLaunchReadiness(true);
        if (typeof window.loadProjects === 'function') window.loadProjects();
        if (typeof window.loadOverview === 'function') window.loadOverview();
      }
    } catch (err) {
      toast(`Network error: ${err.message || err}`);
    } finally {
      feat.readiness.promotingSlug = '';
      renderLaunchReadiness();
    }
  }

  function renderLaunchReadiness() {
    const slot = document.getElementById('launch-readiness-slot');
    if (!slot) return;

    const projects = feat.readiness.projects;
    const avgPct = projects.length
      ? Math.round(projects.reduce((acc, p) => acc + p.readiness_pct, 0) / projects.length)
      : 0;

    slot.innerHTML = `
      <section class="lc-readiness-panel" id="launch-readiness-panel">
        <div class="lc-readiness-head" onclick="window.lcToggleReadinessCollapse()">
          <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
            <strong style="font-size:14.5px;">🚀 Launch Readiness &amp; Promotion Punchlist</strong>
            ${projects.length ? `<span class="pill blue">${projects.length} project${projects.length === 1 ? '' : 's'} · ${avgPct}% avg</span>` : ''}
            ${feat.readiness.cliName ? `<span class="pill neutral" style="font-size:11px;">via <code>${escHtml(feat.readiness.cliName)}</code></span>` : ''}
          </div>
          <div style="display:flex;align-items:center;gap:8px;" onclick="event.stopPropagation()">
            <button type="button" class="mini-btn" onclick="window.lcRefreshReadiness()">Refresh</button>
            <button type="button" class="mini-btn" onclick="window.lcToggleReadinessCollapse()">${feat.readiness.collapsed ? 'Expand ▾' : 'Collapse ▴'}</button>
          </div>
        </div>

        ${!feat.readiness.collapsed ? (
          feat.readiness.loading && !feat.readiness.loaded
            ? `<div style="font-size:12.5px;color:var(--text-muted);">Evaluating Project Register launch punchlists…</div>`
            : (projects.length ? projects.map(p => {
                const isPublicNext = String(p.next_status).toLowerCase() === 'public';
                const meterColor = p.readiness_pct >= 100
                  ? 'var(--success)'
                  : (p.readiness_pct >= 60 ? 'var(--accent)' : 'var(--warning)');
                const isPromoting = feat.readiness.promotingSlug === p.slug;
                return `
                  <article class="lc-readiness-card">
                    <div style="display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;">
                      <div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">
                        <strong style="font-size:14px;">${escHtml(p.name)}</strong>
                        <span class="pill ${p.next_status ? 'amber' : 'green'}">
                          ${p.next_status ? `${escHtml(p.current_status)} ➔ ${escHtml(p.next_status)}` : `${escHtml(p.current_status)} ✓`}
                        </span>
                      </div>
                      <span style="font-size:13px;font-weight:700;color:${meterColor};">${p.readiness_pct}% Ready</span>
                    </div>

                    <div class="lc-meter-track">
                      <div class="lc-meter-fill" style="width:${p.readiness_pct}%;background:${meterColor};"></div>
                    </div>

                    ${p.checks.length ? `
                      <div class="lc-punchlist-row">
                        ${p.checks.map(c => `
                          <span class="lc-check-pill ${c.passed ? 'ok' : 'pending'}" title="${escHtml(c.detail)}">
                            <span>${c.passed ? '✓' : '○'}</span>
                            <span>${escHtml(c.label)}</span>
                          </span>
                        `).join('')}
                      </div>
                    ` : ''}

                    ${isPublicNext ? `
                      <div class="lc-public-launch-note">
                        ✨ Promotes to Public &amp; auto-dispatches WebsiteGuardian PR!
                      </div>
                    ` : ''}

                    <div style="display:flex;align-items:center;justify-content:space-between;gap:8px;flex-wrap:wrap;padding-top:2px;">
                      <button type="button" class="mini-btn" onclick="window.lcJumpChaosForProject('${escHtml(p.slug)}')">💥 Break My App</button>
                      ${p.next_status ? `
                        <button
                          type="button"
                          class="quiet-btn ${isPublicNext ? 'primary' : 'success'}"
                          ${!p.can_promote || Boolean(feat.readiness.promotingSlug) ? 'disabled' : ''}
                          onclick="window.lcPromoteProject('${escHtml(p.slug)}', '${escHtml(p.yard)}', '${escHtml(p.next_status)}')"
                        >
                          ${isPromoting ? 'Promoting…' : `Promote to ${escHtml(p.next_status.charAt(0).toUpperCase() + p.next_status.slice(1))}`}
                        </button>
                      ` : `<span class="pill green">Public &amp; Live</span>`}
                    </div>
                  </article>
                `;
              }).join('') : `<div class="empty-box" style="padding:16px;">No active projects returned from the Project Register punchlist.</div>`)
        ) : ''}
      </section>
    `;
  }

  window.lcToggleReadinessCollapse = () => {
    feat.readiness.collapsed = !feat.readiness.collapsed;
    renderLaunchReadiness();
  };
  window.lcRefreshReadiness = () => loadLaunchReadiness(true);
  window.lcPromoteProject = (slug, yard, nextStatus) => promoteProjectStage(slug, yard, nextStatus);
  window.lcJumpChaosForProject = (slug) => {
    feat.arena.tab = 'chaos';
    feat.arena.chaos.selectedTarget = slug || 'lastcorp';
    window.switchStage('arena');
  };

  // ============================================================================
  // 9. CONTEXTUAL G — Compact Career Badges Strip (#agent-career-strip)
  // ============================================================================
  function fallbackCareerStatsFor(agentId) {
    const deliveries = (appUi().shipped?.deliveries || []).filter(d => d.actor === agentId);
    const totalShipped = deliveries.length;
    const now = Date.now();
    const sevenDaysAgo = now - 7 * 86400 * 1000;
    const streak7d = deliveries.filter(d => (Date.parse(d.timestamp || '') || 0) >= sevenDaysAgo).length;
    const xp = totalShipped * 120 + streak7d * 40;
    const rankTitle = xp >= 1200 ? 'Principal Guardian' : (xp >= 500 ? 'Staff Guardian' : (xp >= 150 ? 'Senior Sentinel' : 'Active Guardian'));
    const awards = [];
    if (streak7d >= 3) awards.push('🔥 Hot Streak');
    if (totalShipped >= 5) awards.push('🎯 Proven Shipper');
    return {
      agent_id: agentId,
      rank_title: rankTitle,
      xp,
      streak_7d: streak7d,
      total_shipped: totalShipped,
      first_try_green_pct: null,
      awards,
    };
  }

  function renderCareerStrip() {
    const strip = document.getElementById('agent-career-strip');
    if (!strip) return;
    const agentId = appUi().selectedAgentId || 'CEO';
    const card =
      feat.arena.scorecards.items.find(g => g.agent_id === agentId) ||
      fallbackCareerStatsFor(agentId);

    const awardsHtml = (card.awards || []).slice(0, 3)
      .map(a => `<span class="lc-award-pill">${escHtml(a)}</span>`)
      .join('');

    strip.innerHTML = `
      <div class="lc-career-strip-left">
        <span class="lc-career-rank">🏅 ${escHtml(card.rank_title)}</span>
        <span class="lc-career-stat">· ${escHtml(card.xp)} XP</span>
        <span class="lc-career-stat">· 🔥 ${escHtml(card.streak_7d)} merged (7d)</span>
        <span class="lc-career-stat">· ${escHtml(card.total_shipped)} shipped</span>
        ${card.first_try_green_pct !== null && card.first_try_green_pct !== undefined ? `<span class="lc-career-stat">· 🎯 ${escHtml(Math.round(Number(card.first_try_green_pct)))}% 1st-try green</span>` : ''}
        <span class="lc-award-list">${awardsHtml}</span>
      </div>
      <button type="button" class="link-btn" style="flex-shrink:0;" onclick="window.lcOpenGuardianScorecard()">Scorecards →</button>
    `;
  }

  window.lcOpenGuardianScorecard = () => {
    feat.arena.tab = 'scorecards';
    window.switchStage('arena');
  };

  // ============================================================================
  // 10. Global Keyboard Shortcuts (Decision Deck Y/N/R/M + Esc for Spectator)
  // ============================================================================
  function installKeyboardShortcuts() {
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && feat.spectator.open) {
        e.preventDefault();
        closeSpectator();
        return;
      }

      if (appUi().stageMode !== 'deck') return;
      if (e.metaKey || e.ctrlKey || e.altKey) return;

      // Ignore if typing inside an input/textarea/select/contenteditable or if any modal/drawer is open
      const active = document.activeElement;
      const tag = (active?.tagName || '').toLowerCase();
      if (tag === 'input' || tag === 'textarea' || tag === 'select' || active?.isContentEditable) {
        return;
      }
      if (
        feat.spectator.open ||
        appUi().diagOpen ||
        !document.getElementById('modal-task')?.hidden ||
        !document.getElementById('modal-hire')?.hidden ||
        !document.getElementById('modal-cmdk')?.hidden
      ) {
        return;
      }
      if (!feat.deck.cards.length || feat.deck.inboxZero || feat.deck.acting) return;

      const k = e.key.toLowerCase();
      if (k === 'y') {
        e.preventDefault();
        actOnDecisionCard('approve');
      } else if (k === 'n') {
        e.preventDefault();
        actOnDecisionCard('reject');
      } else if (k === 'r') {
        e.preventDefault();
        feat.deck.redirectOpen = true;
        renderDeckStage();
      } else if (k === 'm') {
        const card = feat.deck.cards[feat.deck.activeIndex];
        if (card && (card.pr_url || card.pr_number)) {
          e.preventDefault();
          actOnDecisionCard('merge');
        }
      }
    });
  }

  // ============================================================================
  // Boot
  // ============================================================================
  function bootStudioFeatures() {
    mountStudioShell();
    installHooks();
    installKeyboardShortcuts();

    window.renderSidebar();
    renderCareerStrip();

    // Respect initial deep-link hash (#view=deck | war-room | floor | arena | projects)
    const hash = window.location.hash.replace(/^#/, '');
    const params = new URLSearchParams(hash);
    const initialView = params.get('view');
    if (initialView && STUDIO_STAGES.includes(initialView)) {
      window.switchStage(initialView);
    } else if (appUi().stageMode === 'projects') {
      loadLaunchReadiness(false);
    }
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', bootStudioFeatures, { once: true });
  } else {
    bootStudioFeatures();
  }
})();
