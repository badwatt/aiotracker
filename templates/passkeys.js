(() => {
  const b64u = buffer => {
    const bytes = new Uint8Array(buffer);
    let text = '';
    for (const byte of bytes) text += String.fromCharCode(byte);
    return btoa(text).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '');
  };
  const fromB64u = value => {
    const text = atob(value.replace(/-/g, '+').replace(/_/g, '/'));
    return Uint8Array.from(text, c => c.charCodeAt(0));
  };
  const setStatus = (element, message) => {
    if (element) element.textContent = message;
  };
  async function post(path, body) {
    const response = await fetch(path, {
      method: 'POST',
      headers: {'Content-Type': 'application/json'},
      body: JSON.stringify(body)
    });
    const data = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(data.error || ('Error ' + response.status));
    return data;
  }
  const supported = () => window.PublicKeyCredential && navigator.credentials;
  const add = document.getElementById('add-passkey');
  if (add) {
    add.addEventListener('click', async () => {
      const status = document.getElementById('passkey-status');
      if (!supported()) {
        setStatus(status, 'Este navegador no permite passkeys.');
        return;
      }
      add.disabled = true;
      setStatus(status, 'Preparando passkey…');
      try {
        const start = await post('/passkeys/register/start', {});
        const options = start.options;
        options.challenge = fromB64u(options.challenge);
        options.user.id = fromB64u(options.user.id);
        options.excludeCredentials = (options.excludeCredentials || []).map(item => ({...item, id: fromB64u(item.id)}));
        const credential = await navigator.credentials.create({publicKey: options});
        const response = credential.response;
        const name = (document.getElementById('passkey-name')?.value || '').trim();
        await post('/passkeys/register/finish', {
          challengeId: start.challengeId,
          credentialId: b64u(credential.rawId),
          clientDataJSON: b64u(response.clientDataJSON),
          attestationObject: b64u(response.attestationObject),
          name
        });
        if (location.hash === '#cuenta') location.reload();
        else location.href = '/#cuenta';
      } catch (error) {
        setStatus(status, error.message || 'No se pudo crear la passkey.');
        add.disabled = false;
      }
    });
  }
  const login = document.getElementById('passkey-login');
  if (login) {
    login.addEventListener('click', async () => {
      const status = document.getElementById('passkey-status');
      if (!supported()) {
        setStatus(status, 'Este navegador no permite passkeys.');
        return;
      }
      login.disabled = true;
      setStatus(status, 'Esperando tu passkey…');
      try {
        const email = document.querySelector('input[name=email]')?.value || '';
        const start = await post('/passkeys/login/start', {email});
        const options = start.options;
        options.challenge = fromB64u(options.challenge);
        options.allowCredentials = (options.allowCredentials || []).map(item => ({...item, id: fromB64u(item.id)}));
        const assertion = await navigator.credentials.get({publicKey: options});
        const response = assertion.response;
        await post('/passkeys/login/finish', {
          challengeId: start.challengeId,
          credentialId: b64u(assertion.rawId),
          clientDataJSON: b64u(response.clientDataJSON),
          authenticatorData: b64u(response.authenticatorData),
          signature: b64u(response.signature),
          userHandle: response.userHandle ? b64u(response.userHandle) : null
        });
        location.href = '/';
      } catch (error) {
        setStatus(status, error.message || 'No se pudo iniciar sesión con passkey.');
        login.disabled = false;
      }
    });
  }
})();
