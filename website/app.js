(function () {
  'use strict';

  var root = document.documentElement;
  var toggle = document.getElementById('theme-toggle');
  var toggleLabel = document.getElementById('theme-toggle-label');
  var copyStatus = document.getElementById('copy-status');
  var statusTimer = null;

  function currentTheme() {
    return root.dataset.theme === 'light' ? 'light' : 'dark';
  }

  function renderThemeButton() {
    if (!toggle) {
      return;
    }
    var theme = currentTheme();
    var next = theme === 'dark' ? 'light' : 'dark';
    if (toggleLabel) {
      toggleLabel.textContent = next === 'light' ? 'Light' : 'Dark';
    }
    toggle.setAttribute('aria-label', 'Switch to ' + next + ' theme');
  }

  function applyTheme(theme, persist) {
    root.dataset.theme = theme;
    if (persist) {
      try {
        localStorage.setItem('dingo-site-theme', theme);
      } catch (e) {
        /* Storage can be unavailable in private browsing. */
      }
    }
    renderThemeButton();
  }

  if (toggle) {
    renderThemeButton();
    toggle.addEventListener('click', function () {
      applyTheme(currentTheme() === 'dark' ? 'light' : 'dark', true);
    });
  }

  if (window.matchMedia) {
    var query = window.matchMedia('(prefers-color-scheme: light)');
    var onChange = function (event) {
      var saved = null;
      try {
        saved = localStorage.getItem('dingo-site-theme');
      } catch (e) {
        saved = null;
      }
      if (saved !== 'light' && saved !== 'dark') {
        applyTheme(event.matches ? 'light' : 'dark', false);
      }
    };
    if (query.addEventListener) {
      query.addEventListener('change', onChange);
    } else if (query.addListener) {
      query.addListener(onChange);
    }
  }

  function announce(message) {
    if (!copyStatus) {
      return;
    }
    copyStatus.textContent = message;
    if (statusTimer) {
      window.clearTimeout(statusTimer);
    }
    statusTimer = window.setTimeout(function () {
      copyStatus.textContent = '';
    }, 2400);
  }

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) {
      return navigator.clipboard.writeText(text);
    }
    return new Promise(function (resolve, reject) {
      var area = document.createElement('textarea');
      area.value = text;
      area.setAttribute('readonly', '');
      area.style.position = 'fixed';
      area.style.opacity = '0';
      document.body.appendChild(area);
      area.select();
      try {
        if (document.execCommand('copy')) {
          resolve();
        } else {
          reject(new Error('copy failed'));
        }
      } catch (e) {
        reject(e);
      } finally {
        document.body.removeChild(area);
      }
    });
  }

  var copyButtons = document.querySelectorAll('[data-copy-target]');
  Array.prototype.forEach.call(copyButtons, function (button) {
    button.addEventListener('click', function () {
      var target = document.getElementById(button.getAttribute('data-copy-target'));
      if (!target) {
        return;
      }
      var text = target.textContent.trim();
      copyText(text).then(
        function () {
          var original = button.textContent;
          button.textContent = 'Copied';
          announce('Install command copied to clipboard.');
          window.setTimeout(function () {
            button.textContent = original;
          }, 1600);
        },
        function () {
          announce('Copy failed. Select the command and copy it manually.');
        }
      );
    });
  });
})();
