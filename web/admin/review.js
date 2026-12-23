async function refreshNetwork() {
    const card = stEl('network-card');
    card.hidden = true;
    try {
        const info = await apiGet('/settings/network');
        if (typeof info.local !== 'boolean') return;
        const button = stEl('network-change');
        stEl('network-state').textContent = info.local ? 'Only this computer can connect directly.' : 'Bunko is configured to accept network connections.';
        stEl('network-lock').textContent = info.locked_by ? 'The launch setting ' + info.locked_by + ' controls the address.'
            : info.editable ? 'Changing this setting requires a server restart.'
            : 'Manage the listening address on the server computer. Custom addresses are managed outside Bunko.';
        button.hidden = !info.editable;
        button.disabled = false;
        button.textContent = info.local ? 'Allow network connections…' : 'Limit to this computer…';
        button.onclick = async () => {
            const message = info.local
                ? 'Allow connections on all IPv4 network interfaces? People who can reach this server can use any guest access you allow. Check your network and guest settings before continuing.'
                : 'Limit direct connections to this computer? Other devices will lose their connection.';
            if (!confirm(message + ' Bunko will restart if supported.')) return;
            button.disabled = true;
            try {
                const result = await apiPut('/settings/network', {allow_network:info.local});
                stEl('network-result').textContent = result.restarting ? 'Restarting Bunko…' : 'Saved. Restart Bunko to use the new address.';
                if (result.restarting) {
                    await waitForRestart();
                    location.reload();
                }
            } catch (e) {
                button.disabled = false;
                stEl('network-result').textContent = e.message;
            }
        };
        card.hidden = false;
    } catch (e) {
        if (e.status !== 404) showToast(e.message, 'error');
    }
}
