// The setup page. The Rust side does the work and sends a status after every change;
// this page shows the status and passes on six buttons.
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
  for (const button of document.querySelectorAll('button')) {
    button.disabled = false;
  }
  // While Codex installs or the browser shows the sign-in, only Not now can be pressed.
  const busy = status.state === 'needs_ai' && Boolean(status.ai);
  document.getElementById('sign-in').disabled = busy;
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
press('sign-in', 'sign_in_ai');
press('not-now', 'skip_ai');
press('continue', 'acknowledge_notices');
press('retry', 'retry');

listen('status', (event) => show(event.payload));
invoke('get_status').then(show);
