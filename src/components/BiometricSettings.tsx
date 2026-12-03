import { useEffect, useState } from 'react';
import { biometricStatus, disableBiometric, enableBiometric } from '../lib/api';
import type { BiometricStatus } from '../lib/api';

export function BiometricSettings() {
  const [status, setStatus] = useState<BiometricStatus | null>(null);
  const [open, setOpen] = useState(false);
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let cancelled = false;
    biometricStatus()
      .then((value) => {
        if (!cancelled) setStatus(value);
      })
      .catch(() => undefined);
    return () => {
      cancelled = true;
    };
  }, []);

  if (status === null || !status.available) return null;

  const handleEnable = async () => {
    setBusy(true);
    setError(null);
    try {
      setStatus(await enableBiometric());
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  const handleDisable = async () => {
    if (password.length === 0) return;
    setBusy(true);
    setError(null);
    try {
      setStatus(await disableBiometric(password));
      setPassword('');
      setOpen(false);
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="bio-settings">
      <button
        className="btn btn-sm"
        onClick={() => {
          if (status.enabled) {
            setOpen((value) => !value);
            setError(null);
          } else {
            void handleEnable();
          }
        }}
        disabled={busy}
      >
        {busy ? '处理中…' : status.enabled ? '生物识别：开' : '生物识别：关'}
      </button>
      {open && status.enabled && (
        <div className="bio-panel">
          <p className="bio-hint">输入主密码以关闭生物识别解锁</p>
          <input
            className="input"
            type="password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            placeholder="主密码"
            autoFocus
          />
          {error !== null && <div className="error">{error}</div>}
          <div className="bio-actions">
            <button
              className="btn btn-primary btn-sm"
              onClick={() => void handleDisable()}
              disabled={busy || password.length === 0}
            >
              {busy ? '关闭中…' : '确认关闭'}
            </button>
            <button className="btn btn-sm" onClick={() => setOpen(false)} disabled={busy}>
              取消
            </button>
          </div>
        </div>
      )}
      {error !== null && !open && <div className="error">{error}</div>}
    </div>
  );
}
