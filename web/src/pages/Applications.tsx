import { useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { api, labrat } from '../api/client';
import { Layout, useCrumbs } from '../components/Layout';
import { CopyButton, Empty, ErrorBox, Loading, TimeAgo } from '../components/ui';

// OAuth applications. GitLab manages user and group applications only in its web UI, so
// labrat's UI uses labrat's `/-/labrat/oauth/...` endpoints for them; instance applications
// come from the applications API (`/api/v4/applications`).

/** The scopes GitLab's application form offers. */
const APP_SCOPES = [
  'api',
  'read_api',
  'read_user',
  'create_runner',
  'manage_runner',
  'k8s_proxy',
  'read_repository',
  'write_repository',
  'read_virtual_registry',
  'write_virtual_registry',
  'read_observability',
  'write_observability',
  'ai_features',
  'sudo',
  'admin_mode',
  'read_service_ping',
  'openid',
  'profile',
  'email',
];

export interface OAuthApp {
  id: number;
  application_id: string;
  application_name: string;
  callback_url: string;
  confidential: boolean;
  scopes: string[];
  secret?: string;
  trusted?: boolean;
  device_code_enabled?: boolean;
  dynamic?: boolean;
  created_at?: string;
}

interface Authorized {
  id: number;
  application_name: string;
  authorized_at: string;
  scopes: string[];
}

type Owner = { owner: 'user' } | { owner: 'group'; group: string } | { owner: 'instance' };

function ownerQuery(o: Owner) {
  return o.owner === 'group' ? { owner: 'group', group: o.group } : { owner: o.owner };
}

function AppForm({ owner, onCreated }: { owner: Owner; onCreated: (a: OAuthApp) => void }) {
  const [name, setName] = useState('');
  const [uri, setUri] = useState('');
  const [confidential, setConfidential] = useState(true);
  const [device, setDevice] = useState(false);
  const [trusted, setTrusted] = useState(false);
  const [scopes, setScopes] = useState<string[]>(['api']);
  const m = useMutation({
    mutationFn: () =>
      labrat<OAuthApp>('POST', '/oauth/applications', {
        ...ownerQuery(owner),
        name,
        redirect_uri: uri,
        scopes: scopes.join(' '),
        confidential,
        device_code_enabled: device,
        trusted: owner.owner === 'instance' ? trusted : undefined,
      }),
    onSuccess: (a) => {
      setName('');
      setUri('');
      onCreated(a);
    },
  });
  return (
    <div className="card">
      <div className="card-head">Add new application</div>
      <div className="card-body">
        <ErrorBox error={m.error} />
        <form
          onSubmit={(e) => {
            e.preventDefault();
            m.mutate();
          }}
        >
          <label className="field">
            <span className="label">Name</span>
            <input type="text" value={name} required onChange={(e) => setName(e.target.value)} />
          </label>
          <label className="field">
            <span className="label">Redirect URI</span>
            <textarea rows={3} value={uri} required onChange={(e) => setUri(e.target.value)} placeholder="https://example.com/callback" />
            <span className="small subtle">Use one line per URI.</span>
          </label>
          {owner.owner === 'instance' && (
            <label className="check">
              <input type="checkbox" checked={trusted} onChange={(e) => setTrusted(e.target.checked)} /> Trusted
              <span className="small subtle"> — users aren't asked to authorize the application.</span>
            </label>
          )}
          <label className="check">
            <input type="checkbox" checked={confidential} onChange={(e) => setConfidential(e.target.checked)} /> Confidential
            <span className="small subtle"> — the application can keep its secret (not a mobile app or a single-page app).</span>
          </label>
          <label className="check">
            <input type="checkbox" checked={device} onChange={(e) => setDevice(e.target.checked)} /> Enable device authorization grant flow
          </label>
          <div className="field">
            <span className="label-text">Scopes</span>
            {APP_SCOPES.map((s) => (
              <label key={s} className="check">
                <input type="checkbox" checked={scopes.includes(s)} onChange={(e) => setScopes(e.target.checked ? [...scopes, s] : scopes.filter((x) => x !== s))} />
                <code>{s}</code>
              </label>
            ))}
          </div>
          <button className="btn btn-confirm" disabled={!name || !uri || m.isPending}>
            Save application
          </button>
        </form>
      </div>
    </div>
  );
}

function Created({ app }: { app: OAuthApp }) {
  return (
    <div className="alert alert-success">
      <div style={{ marginBottom: 6 }}>
        The application was created successfully. <strong>{app.application_name}</strong>
      </div>
      <div className="small">Application ID</div>
      <div className="clone-box">
        <input type="text" readOnly value={app.application_id} />
        <CopyButton text={app.application_id} />
      </div>
      {app.secret && (
        <>
          <div className="small" style={{ marginTop: 6 }}>
            Secret — copy it now; you won’t see it again.
          </div>
          <div className="clone-box">
            <input type="text" readOnly value={app.secret} />
            <CopyButton text={app.secret} />
          </div>
        </>
      )}
    </div>
  );
}

function AppTable({ apps, onDelete, onRenew }: { apps: OAuthApp[]; onDelete: (a: OAuthApp) => void; onRenew: (a: OAuthApp) => void }) {
  if (!apps.length) return <Empty title="No applications yet." />;
  return (
    <div className="table-wrap">
      <table className="table">
        <thead>
          <tr>
            <th>Name</th>
            <th>Application ID</th>
            <th>Callback URL</th>
            <th>Scopes</th>
            <th>Flags</th>
            <th />
          </tr>
        </thead>
        <tbody>
          {apps.map((a) => (
            <tr key={a.id}>
              <td>
                <strong>{a.application_name}</strong>
              </td>
              <td className="small">
                <code>{a.application_id.slice(0, 12)}…</code> <CopyButton text={a.application_id} />
              </td>
              <td className="small" style={{ whiteSpace: 'pre-line' }}>
                {a.callback_url}
              </td>
              <td className="small">{a.scopes.join(', ')}</td>
              <td className="small">
                {[a.confidential ? 'confidential' : 'public', a.trusted && 'trusted', a.device_code_enabled && 'device flow', a.dynamic && 'dynamic'].filter(Boolean).join(', ')}
              </td>
              <td style={{ textAlign: 'right', whiteSpace: 'nowrap' }}>
                <button className="btn btn-sm" onClick={() => confirm(`Renew the secret of ${a.application_name}? The old one stops working.`) && onRenew(a)}>
                  Renew secret
                </button>{' '}
                <button className="btn btn-sm btn-danger-secondary" onClick={() => confirm(`Delete ${a.application_name}? Its tokens stop working.`) && onDelete(a)}>
                  Delete
                </button>
              </td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

/** Applications of a user, a group or the instance, with creating, renewing and deleting. */
export function OAuthApplications({ owner }: { owner: Owner }) {
  const qc = useQueryClient();
  const key = ['oauth-apps', owner];
  const [shown, setShown] = useState<OAuthApp | null>(null);
  const q = useQuery({ queryKey: key, queryFn: () => labrat<OAuthApp[]>('GET', '/oauth/applications', undefined, ownerQuery(owner)) });
  const del = useMutation({
    mutationFn: (a: OAuthApp) => labrat('DELETE', `/oauth/applications/${a.id}`),
    onSuccess: () => qc.invalidateQueries({ queryKey: key }),
  });
  const renew = useMutation({
    mutationFn: (a: OAuthApp) => labrat<OAuthApp>('POST', `/oauth/applications/${a.id}/renew`),
    onSuccess: (a) => {
      setShown(a);
      qc.invalidateQueries({ queryKey: key });
    },
  });
  return (
    <>
      {shown && <Created app={shown} />}
      <AppForm
        owner={owner}
        onCreated={(a) => {
          setShown(a);
          qc.invalidateQueries({ queryKey: key });
        }}
      />
      <h3 style={{ margin: '24px 0 8px' }}>Your applications</h3>
      <ErrorBox error={q.error || del.error || renew.error} />
      {q.isLoading ? <Loading /> : <AppTable apps={q.data ?? []} onDelete={(a) => del.mutate(a)} onRenew={(a) => renew.mutate(a)} />}
    </>
  );
}

function AuthorizedApplications() {
  const qc = useQueryClient();
  const q = useQuery({ queryKey: ['oauth-authorized'], queryFn: () => labrat<Authorized[]>('GET', '/oauth/authorized_applications') });
  const revoke = useMutation({
    mutationFn: (a: Authorized) => labrat('DELETE', `/oauth/authorized_applications/${a.id}`),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['oauth-authorized'] }),
  });
  return (
    <>
      <h3 style={{ margin: '24px 0 8px' }}>Authorized applications</h3>
      <ErrorBox error={q.error || revoke.error} />
      {q.isLoading ? (
        <Loading />
      ) : !q.data?.length ? (
        <Empty title="You don't have any authorized applications." />
      ) : (
        <div className="table-wrap">
          <table className="table">
            <thead>
              <tr>
                <th>Name</th>
                <th>Authorized at</th>
                <th>Scope</th>
                <th />
              </tr>
            </thead>
            <tbody>
              {q.data.map((a) => (
                <tr key={a.id}>
                  <td>
                    <strong>{a.application_name}</strong>
                  </td>
                  <td className="small">
                    <TimeAgo at={a.authorized_at} />
                  </td>
                  <td className="small">{a.scopes.join(', ')}</td>
                  <td style={{ textAlign: 'right' }}>
                    <button className="btn btn-sm btn-danger-secondary" onClick={() => confirm(`Revoke access for ${a.application_name}?`) && revoke.mutate(a)}>
                      Revoke
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}
    </>
  );
}

/** User settings > Applications (`/-/user_settings/applications`). */
export function UserApplications() {
  useCrumbs([{ label: 'User settings' }, { label: 'Applications' }]);
  return (
    <Layout>
      <div className="page-head">
        <h1>Applications</h1>
      </div>
      <p className="subtle">
        Manage applications that can use labrat as an OAuth provider, and applications that you've authorized to use your account.
      </p>
      <OAuthApplications owner={{ owner: 'user' }} />
      <AuthorizedApplications />
    </Layout>
  );
}

/** Admin area > Applications (`/admin/applications`): the instance's applications. */
export function AdminApplications() {
  useCrumbs([{ label: 'Admin area' }, { label: 'Applications' }]);
  const all = useQuery({ queryKey: ['oauth-apps-api'], queryFn: () => api.get<OAuthApp[]>('/applications') });
  return (
    <Layout>
      <div className="page-head">
        <h1>Instance OAuth applications</h1>
      </div>
      <p className="subtle">
        Applications here can be trusted: users then aren't asked to authorize them. The applications API (<code>/api/v4/applications</code>) lists{' '}
        {all.data ? `${all.data.length} instance application${all.data.length === 1 ? '' : 's'}` : 'them'}.
      </p>
      <OAuthApplications owner={{ owner: 'instance' }} />
    </Layout>
  );
}

/** Group settings > Applications (`/groups/<path>/-/settings/applications`). */
export function GroupApplications({ group }: { group: string }) {
  return (
    <>
      <div className="page-head">
        <h1>Group applications</h1>
      </div>
      <p className="subtle">Manage applications that can use labrat as an OAuth provider on behalf of this group.</p>
      <OAuthApplications owner={{ owner: 'group', group }} />
    </>
  );
}
