'use strict';
'require view';
'require form';
'require rpc';
'require poll';
'require ui';
var callStatus = rpc.declare({ object: 'cache-meshy', method: 'status' });
var callClients = rpc.declare({ object: 'cache-meshy', method: 'clients' });
var callTest = rpc.declare({ object: 'cache-meshy', method: 'test_cache' });
var callRestart = rpc.declare({ object: 'cache-meshy', method: 'restart' });
return view.extend({
	render: function() {
		var m, s, o;
		m = new form.Map('cache-meshy', _('Cache-Meshy (MeshyGate)'),
			_('Steers Microsoft download traffic (TCP/80) to your Cache-Meshy server. DNS answers are unchanged; if the cache is down, steering is removed automatically (fail-open).'));
		s = m.section(form.NamedSection, 'main', 'cache-meshy', _('Settings'));
		o = s.option(form.Flag, 'enabled', _('Enable steering'));
		o = s.option(form.Value, 'cache_ip', _('Cache server IP'));
		o.datatype = 'ip4addr'; o.rmempty = false;
		o = s.option(form.Value, 'cache_port', _('Cache proxy port')); o.datatype = 'port'; o.default = '80';
		o = s.option(form.Value, 'panel_port', _('Cache panel port')); o.datatype = 'port'; o.default = '8080';
		o = s.option(form.DynamicList, 'domain', _('Steered domains'));
		o.datatype = 'hostname';
		o = s.option(form.Value, 'health_interval', _('Health check interval (s)')); o.datatype = 'uinteger'; o.default = '15';
		o = s.option(form.Value, 'fail_threshold', _('Failures before fail-open')); o.datatype = 'uinteger'; o.default = '3';
		o = s.option(form.Flag, 'fail_open', _('Fail-open when cache is down')); o.default = '1';
		o = s.option(form.Button, '_test', _('Test cache connection'));
		o.onclick = function() {
			return callTest().then(function(r) {
				ui.addNotification(null, E('p', r && r.reachable ? _('Cache server is reachable.') : _('Cache server is NOT reachable.')), r && r.reachable ? 'info' : 'warning');
			});
		};
		o = s.option(form.Button, '_restart', _('Restart MeshyGate'));
		o.onclick = function() { return callRestart(); };
		var status = E('div', { 'class': 'cbi-section' }, [
			E('h3', _('Status')), E('div', { 'id': 'cm-status' }, _('Loading…')),
			E('h3', _('LAN clients')), E('div', { 'id': 'cm-clients' }, _('Loading…'))
		]);
		poll.add(function() {
			return Promise.all([callStatus(), callClients()]).then(function(res) {
				var st = res[0] || {}, cl = (res[1] && res[1].clients) || [];
				var el = document.getElementById('cm-status');
				if (el) el.textContent =
					_('Enabled') + ': ' + (st.enabled ? _('yes') : _('no')) +
					' · ' + _('Healthy') + ': ' + (st.healthy ? _('yes') : _('no')) +
					' · ' + _('Steering') + ': ' + (st.steering || 'off') +
					' · ' + _('Cache IP') + ': ' + (st.cache_ip || '-') +
					' · ' + _('Known Microsoft IPs') + ': ' + (st.set_size || 0) +
					' · ' + _('Steered bytes') + ': ' + (st.bytes || 0);
				var ce = document.getElementById('cm-clients');
				if (ce) ce.textContent = cl.length ?
					cl.map(function(c) { return (c.hostname || '?') + ' ' + c.ip + ' ' + c.mac; }).join('\n') :
					_('No DHCP clients seen.');
			});
		}, 5);
		return m.render().then(function(node) { node.appendChild(status); return node; });
	}
});
