'use strict';
'require form';
'require fs';
'require poll';
'require rpc';
'require uci';
'require ui';
'require view';

const APP_VERSION = '0.2.0';
const RUN_VER_FILE = '/tmp/mio.ver';
const PKG_VER_FILE = '/usr/share/mio/version';
const LOG_FILE = '/tmp/log/mio.log';

const callServiceList = rpc.declare({
    object: 'service',
    method: 'list',
    params: ['name'],
    expect: { '': {} }
});

const SS_KEY_BYTES = {
    '2022-blake3-aes-128-gcm': 16,
    '2022-blake3-aes-256-gcm': 32,
    '2022-blake3-chacha20-poly1305': 32
};
const SS_KEY = { 16: /^[A-Za-z0-9+/]{21}[AQgw]==$/, 32: /^[A-Za-z0-9+/]{42}[AEIMQUYcgkosw048]=$/ };

function getStatus() {
    return callServiceList('mio').then(
        res => Boolean(res?.mio?.instances?.mio?.running),
        () => null
    );
}

function readOptional(path) {
    return fs.read(path).catch(err => {
        if (err.name == 'NotFoundError' || err.name == 'NoDataError')
            return '';
        throw err;
    });
}

function showLogModal() {
    const textarea = E('textarea', {
        'class': 'cbi-input-textarea',
        'style': 'width: 100%; min-height: 240px; font-family: monospace; font-size: 12px; resize: vertical; contain: content;',
        'readonly': 'readonly',
        'wrap': 'off'
    });
    let prev = null;

    function show(text) {
        if (prev === text)
            return;
        prev = text;
        const atBottom = textarea.scrollTop + textarea.clientHeight >= textarea.scrollHeight - 1;
        textarea.value = text;
        if (atBottom)
            textarea.scrollTop = textarea.scrollHeight;
    }

    function load() {
        if (!textarea.isConnected)
            return poll.remove(load);
        return readOptional(LOG_FILE).then(
            data => show(data.trim() || _('No log data')),
            err => show(_('Unable to load log data: %s').format(err?.message ?? err))
        );
    }

    function clear() {
        return fs.write(LOG_FILE, '').then(load, err => {
            prev = null;
            textarea.value = _('Unable to clear log data: %s').format(err?.message ?? err);
        });
    }

    ui.showModal(_('Mio Log'), [
        E('div', { 'class': 'cbi-section' }, [textarea]),
        E('div', {}, [
            E('button', { 'class': 'cbi-button cbi-button-negative', 'click': clear }, _('Clear')),
            ' ',
            E('button', { 'class': 'cbi-button cbi-button-neutral', 'click': ui.hideModal }, _('Close'))
        ])
    ]);

    show(_('Loading...'));
    load();
    poll.add(load, 5);
}

function toggle(section, name, title) {
    const o = section.option(form.ListValue, name, title);
    o.value('1', _('Enable'));
    o.value('0', _('Disable'));
    o.default = '0';
    o.rmempty = false;
}

return view.extend({
    load: function () {
        return Promise.all([
            readOptional(RUN_VER_FILE).catch(() => ''),
            readOptional(PKG_VER_FILE).catch(() => ''),
            getStatus(),
            uci.load('mio')
        ]);
    },

    render: function ([runVer, pkgVer, running]) {
        const coreVer = runVer.trim() || pkgVer.trim();
        const statusEl = E('span', { 'style': 'font-weight: bold;' });
        let prevRunning;
        const setStatus = state => {
            if (state === prevRunning)
                return;
            prevRunning = state;
            statusEl.style.color = state == null ? 'gray' : (state ? 'green' : 'red');
            statusEl.textContent = state == null ? _('Unknown') : (state ? _('Running') : _('Not Running'));
        };
        setStatus(running);

        const cellStyle = 'text-align: center;';
        const columns = [
            [_('App Version'), APP_VERSION],
            [_('Core Version'), coreVer || _('Unknown')],
            [_('Running Status'), statusEl],
            [_('Log'), E('button', { 'class': 'cbi-button cbi-button-neutral', 'click': showLogModal }, _('View'))]
        ];
        const infoNode = E('div', { 'class': 'cbi-section' }, [
            E('h3', {}, _('Status')),
            E('table', { 'class': 'table cbi-section-table', 'style': 'width: 100%; table-layout: fixed;' }, [
                E('tr', {}, columns.map(([t]) => E('th', { 'style': cellStyle }, t))),
                E('tr', {}, columns.map(([, v]) => E('td', { 'style': cellStyle }, v)))
            ])
        ]);

        const m = new form.Map('mio', _('Mio'),
            _('Shadowsocks server on OpenWrt, helping you access services on your home network from the public internet.'));
        const s = m.section(form.NamedSection, 'main', 'mio', _('Settings'));
        s.addremove = false;

        toggle(s, 'enabled', _('Service'));

        let o = s.option(form.Value, 'port', _('Listen Port'));
        o.datatype = 'range(1024,65535)';
        o.placeholder = '6160';
        o.rmempty = false;

        o = s.option(form.ListValue, 'cipher', _('Cipher'));
        for (const cipher in SS_KEY_BYTES)
            o.value(cipher, cipher);
        o.default = '2022-blake3-aes-128-gcm';
        o.rmempty = false;

        o = s.option(form.Value, 'password', _('Password'));
        o.password = true;
        o.validate = function (section_id, value) {
            if (this.section.formvalue(section_id, 'enabled') != '1')
                return true;
            if (!value)
                return _('Password is required');
            const bytes = SS_KEY_BYTES[this.section.formvalue(section_id, 'cipher')];
            return SS_KEY[bytes].test(value) || _('The key must be %d bytes in base64, e.g. from: openssl rand -base64 %d').format(bytes, bytes);
        };
        o.renderWidget = function () {
            const node = form.Value.prototype.renderWidget.apply(this, arguments);
            const group = node.querySelector('.control-group');
            const input = node.querySelector('input');
            const button = group?.querySelector('button');
            input?.setAttribute('autocomplete', 'new-password');
            if (!group || !input || !button)
                return node;
            group.className = '';
            group.style.cssText = 'position: relative; display: inline-flex;';
            input.style.paddingRight = '2.5rem';
            button.style.cssText = 'position: absolute; top: 0; right: 0; bottom: 0; margin: 0; border-top-left-radius: 0; border-bottom-left-radius: 0;';
            return node;
        };

        toggle(s, 'open_firewall', _('Allow Through Firewall'));

        o = s.option(form.ListValue, 'log_level', _('Log level'));
        o.value('warning', 'warning');
        o.value('info', 'info');
        o.default = 'warning';
        o.rmempty = false;

        function pollStatus() {
            if (!statusEl.isConnected)
                return poll.remove(pollStatus);
            return getStatus().then(setStatus);
        }

        return m.render().then(node => {
            node.insertBefore(infoNode, node.querySelector('.cbi-section'));
            poll.add(pollStatus);
            return node;
        });
    }
});
