// The setup page. The Rust side does the work and sends a status after every change;
// this page shows the status and passes on its buttons.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const sections = ['working', 'needs-lastdb', 'needs-tools', 'needs-ai', 'notices', 'failed'];
const sectionOf = {
  checking: 'working',
  installing: 'working',
  setting_up: 'working',
  starting: 'working',
  needs_lastdb: 'needs-lastdb',
  needs_tools: 'needs-tools',
  needs_ai: 'needs-ai',
  notices: 'notices',
  failed: 'failed',
};
let shownSection;

function show(status) {
  if (status.state === 'ready' && status.url) {
    window.location.replace(status.url);
    return;
  }
  const active = sectionOf[status.state] || 'working';
  for (const id of sections) {
    document.getElementById(id).hidden = id !== active;
  }
  document.getElementById('working-message').textContent = status.message || 'Working';
  document.getElementById('error').textContent = status.error || '';
  const activeSection = document.getElementById(active);
  const announcement = status.message || activeSection.querySelector('.lead').textContent;
  document.getElementById('setup-status').textContent = announcement;
  document.getElementById('setup-shell').setAttribute('aria-busy', active === 'working');
  if (shownSection !== active) {
    activeSection.focus({ preventScroll: true });
    shownSection = active;
  }
  for (const button of document.querySelectorAll('button')) {
    button.disabled = false;
  }
  // While a program installs or the browser shows the sign-in, only Not now can be pressed.
  const busy = status.state === 'needs_ai' && Boolean(status.ai);
  const offered = status.ai_programs && status.ai_programs.length ? status.ai_programs : ['codex'];
  for (const button of document.querySelectorAll('button.sign-in')) {
    button.hidden = !offered.includes(button.dataset.program);
    button.disabled = busy;
  }
  document.getElementById('grok-note').hidden = !offered.includes('grok');
  document.getElementById('ai-message').textContent = busy ? status.message : '';
}

function press(id, command) {
  document.getElementById(id).addEventListener('click', (event) => {
    event.target.disabled = true;
    invoke(command);
  });
}

press('install', 'install_lastdb');
press('tools', 'install_tools');
for (const button of document.querySelectorAll('button.sign-in')) {
  button.addEventListener('click', () => {
    button.disabled = true;
    invoke('sign_in_ai', { program: button.dataset.program });
  });
}
press('not-now', 'skip_ai');
press('continue', 'acknowledge_notices');
press('retry', 'retry');

listen('status', (event) => show(event.payload));
invoke('get_status').then(show);
