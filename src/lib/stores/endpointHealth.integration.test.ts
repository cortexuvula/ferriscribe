import { describe, it, expect, vi } from 'vitest';
const invokeMock = vi.hoisted(() => vi.fn());
vi.mock('@tauri-apps/api/core', () => ({
  invoke: (...args: unknown[]) => invokeMock(...args),
}));
const { settings } = await import('./settings.svelte');
const { endpointHealth } = await import('./endpointHealth.svelte');
describe('Round 2: real stores retry a failed refresh-triggered reload', () => {
  it('retries get_settings after refresh true then one transient read failure then refresh false', async () => {
    const oldConfig = { ...settings.state, ai_provider: 'omlx', omlx_host: '192.168.1.10', omlx_port: 8001, stt_mode: 'local' };
    const nextConfig = { ...oldConfig, omlx_port: 8002 };
    let getCount = 0;
    let refreshCount = 0;
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === 'get_settings') {
        getCount++;
        if (getCount === 1) return oldConfig;
        if (getCount === 2) throw new Error('synthetic transient config read error');
        return nextConfig;
      }
      if (cmd === 'refresh_paired_ports') return ++refreshCount === 1;
      if (cmd === 'get_api_key') return null;
      return undefined;
    });
    await settings.load();
    await endpointHealth.probeNow();
    expect(settings.state.omlx_port).toBe(8001);
    expect(settings.loaded).toBe(true);
    expect(settings.loadError).toBe(false);
    await endpointHealth.probeNow();
    expect(getCount).toBe(3);
    expect(settings.state.omlx_port).toBe(8002);
  });
});
