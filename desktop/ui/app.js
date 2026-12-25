// The setup page. The Rust side does the work and sends a status after every change;
// this page shows the status and passes on four buttons.
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const sections = ['working', 'needs-lastdb', 'needs-tools', 'notices', 'failed'];
const sectionOf = {
  checking: 'working',
  installing: 'working',
  setting_up: 'working',
  starting: 'working',
  needs_lastdb: 'needs-lastdb',
  needs_tools: 'needs-tools',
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
}

function press(id, command) {
  document.getElementById(id).addEventListener('click', (event) => {
    event.target.disabled = true;
    invoke(command);
  });
}

press('install', 'install_lastdb');
press('tools', 'install_tools');
press('continue', 'acknowledge_notices');
press('retry', 'retry');

listen('status', (event) => show(event.payload));
invoke('get_status').then(show);
