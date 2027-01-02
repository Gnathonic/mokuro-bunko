// Login JavaScript

const form = document.getElementById('login-form');
const errorMsg = document.getElementById('error-message');
const submitBtn = document.getElementById('submit-btn');
const headerNav = document.getElementById('header-nav');

function getSessionUser() {
    const userStr = sessionStorage.getItem('mokuro_user');
    if (!userStr) return null;
    try {
        return JSON.parse(userStr);
    } catch (_) {
        return null;
    }
}

async function updateNav() {
    if (!headerNav) return;
    if (window.renderMokuroHeaderNav) {
        await window.renderMokuroHeaderNav('login');
    }
}

let signedOut = false; // then the page does not sign in by itself

// Stays here, unlike on the other pages: leaving would cut off a sign-in sent since.
async function logout() {
    form.reset(); // or the next person here only has to press Sign In
    signedOut = true;
    await window.mokuroAuth.signOut();
    headerNav.querySelector('button')?.remove(); // also when the server is away
    updateNav();
}

updateNav();

// `?next=_admin#server` (an old link's `/_admin#server` too): a page under this
// server's mount only, never another origin.
function safeNext() {
    const next = new URLSearchParams(window.location.search).get('next') || '';
    const root = new URL('.', document.baseURI);
    try {
        const url = new URL(next.replace(/^\//, ''), root);
        if (next && url.origin === root.origin && url.pathname.startsWith(root.pathname)) {
            return url.href;
        }
    } catch (_) { /* not a URL */ }
    return './';
}

// Sent here by a page that needs a sign-in (`?next=`): on this computer, an admin
// account without a password (the simple setup's) signs in by itself. The server names
// it only to a request from this computer, to a server that listens here only.
(async () => {
    if (!new URLSearchParams(window.location.search).get('next')) return;
    try {
        const r = await fetch('login/api/local', { cache: 'no-store' });
        const d = r.ok ? await r.json() : {};
        if (!d.username || signedOut) return;
        await window.mokuroAuth.signIn(d.username, '');
        window.location.replace(safeNext());
    } catch (_) { /* the form, then */ }
})();

form.addEventListener('submit', async (e) => {
    e.preventDefault();
    
    const username = document.getElementById('username').value;
    const password = document.getElementById('password').value;
    
    errorMsg.textContent = '';
    submitBtn.disabled = true;
    submitBtn.textContent = 'Signing in...';
    
    try {
        // The password is checked once and traded for a token; it is not kept.
        await window.mokuroAuth.signIn(username, password);

        // Back where the sign-in was asked for (a path on this server), else home.
        window.location.href = safeNext();
        
    } catch (err) {
        // An empty password works only for an account with none, from this computer.
        errorMsg.textContent = !password && err.message === 'Missing credentials'
            ? 'Enter your password.' : err.message;
        submitBtn.disabled = false;
        submitBtn.textContent = 'Sign In';
    }
});
