module: {
  name = "dirigent_service";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ module ];
      users.users.alice.isNormalUser = true;
      services.dirigent = {
        enable = true;
        user = "alice";
        settings.compaction.reserve = 20000;
        instructions = "Be brief.";
        skills.hello = pkgs.writeTextDir "SKILL.md" "---\ndescription: Says hello\n---\n";
        proxyFile = "/run/secrets/dirigent-proxy";
      };
      systemd.user.services.dirigent.environment = {
        DIRIGENT_UPDATE_URL = "http://127.0.0.1:9/api/v0/updates/stable";
        __NIXOS_SET_ENVIRONMENT_DONE = "1";
      };
      systemd.tmpfiles.rules = [
        ''f /run/secrets/dirigent-proxy 0400 alice users - {"url":"http://127.0.0.1:8317","api_key":"k"}''
      ];
      environment.systemPackages = [
        pkgs.websocat
        (pkgs.writeShellScriptBin "tailscale" "cat /run/tailscale-ips")
      ];
    };

  testScript = ''
    import json

    machine.wait_for_unit("user@1000.service")
    machine.wait_for_unit("dirigent.service", "alice")
    machine.wait_for_open_port(7777)

    home = "/home/alice"
    machine.succeed(
        f"test -L {home}/.config/dirigent/agent.toml",
        f"grep -q 'reserve = 20000' {home}/.config/dirigent/agent.toml",
        f"grep -q 'Be brief.' {home}/.config/dirigent/AGENTS.md",
        f"test -f {home}/.config/dirigent/skills/hello/SKILL.md",
        f"test $(readlink {home}/.local/share/dirigent/proxy.json) = /run/secrets/dirigent-proxy",
        f"test \"$(stat -c %U {home}/.config/dirigent {home}/.local/share/dirigent | sort -u)\" = alice",
    )

    pid = machine.succeed("pgrep -u alice -f /bin/dirigent_service").strip()
    machine.succeed(f"tr '\\0' '\\n' < /proc/{pid}/environ | grep '^PATH=' | grep -q /etc/profiles/per-user/alice/bin")

    def ask(request):
        out = machine.succeed(f"(echo '{json.dumps(request)}'; sleep 10) | websocat -t ws://127.0.0.1:7777/ws")
        return next(m for m in map(json.loads, out.splitlines()) if m.get("reply_to") == request["id"])

    proxy = ask({"type": "list_proxy", "id": 1, "since": 0, "until": 0, "bucket_ms": 1})["proxy"]
    assert proxy["url"] == "http://127.0.0.1:8317" and proxy["key"] and proxy["declared"], proxy

    assert ask({"type": "list_mcp_servers", "id": 6})["declared"]

    said = ask({"type": "save_mcp_server", "id": 2, "name": "x", "config": {"command": "true"}})
    assert said["type"] == "error" and "(a link to /nix/store/" in said["message"], said

    said = ask({"type": "set_proxy", "id": 5, "url": "", "key": "", "management_key": ""})
    assert said["type"] == "error" and "(a link to /run/secrets/dirigent-proxy)" in said["message"], said
    machine.succeed(f"test -L {home}/.local/share/dirigent/proxy.json")

    assert ask({"type": "check_update", "id": 3})["version"] is None
    said = ask({"type": "install_update", "id": 4})
    assert said["type"] == "error" and "doesn't update itself" in said["message"], said

    machine.succeed(
        "su - alice -c 'dirigent_service key add laptop'",
        f"printf '[hosts]\\nthis = \"machine\"\\nother = \"machine:7778\"\\n' > {home}/.config/dirigent/hosts.toml",
    )
    said = ask({"type": "list_hosts", "id": 7})
    assert said["own"] == ["this"] and [h["url"] for h in said["hosts"]] == ["ws://127.0.0.1:7778/ws"], said

    machine.succeed("su - alice -c 'dirigent_service key list' | grep -q laptop")

    def listens_on(port, *ips):
        want = " ".join(sorted(f"{ip}:{port}" for ip in ips))
        return f"test \"$(ss -ltnH 'sport = :{port}' | awk '{{print $4}}' | sort | xargs)\" = '{want}'"

    def wait_for_addresses(*ips):
        machine.wait_until_succeeds(listens_on(7777, *ips), timeout=60)

    wait_for_addresses("127.0.0.1")
    machine.succeed("ip addr add 100.64.0.1/32 dev lo", "printf '100.64.0.1\n100.64.0.2\n' > /run/tailscale-ips")
    wait_for_addresses("100.64.0.1", "127.0.0.1")
    machine.succeed("ip addr add 100.64.0.2/32 dev lo", "echo 100.64.0.2 > /run/tailscale-ips")
    wait_for_addresses("100.64.0.2", "127.0.0.1")
    assert machine.succeed("pgrep -u alice -f /bin/dirigent_service").strip() == pid, "it restarted"

    own_dirs = "--data-dir /tmp/bound/data --config-dir /tmp/bound/config"
    machine.succeed(f"systemd-run --uid=alice -E PATH=$PATH -E DIRIGENT_PORT=7779 -E DIRIGENT_BIND=127.0.0.1 dirigent_service {own_dirs}")
    machine.wait_for_open_port(7779)
    machine.sleep(5)
    machine.succeed("rm /run/tailscale-ips")
    machine.sleep(35)
    machine.succeed(listens_on(7779, "127.0.0.1"), listens_on(7777, "100.64.0.2", "127.0.0.1"))
  '';
}
