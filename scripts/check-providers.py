#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["playwright", "Pillow"]
# ///
"""Exercise provider choices and offers in the desktop pages with synthetic tools."""
import json
import runpy
import sys
from pathlib import Path

from playwright.sync_api import expect, sync_playwright

pictures = runpy.run_path(str(Path(__file__).with_name("readme-pictures.py")))
config = pictures["settings"]()
catalog = pictures["desktop_data"]()[1]
shots = Path(sys.argv[1]) if len(sys.argv) > 1 else None
ready = dict(state="ready", label="ready", checked=True)
codex = dict(name="codex", **ready)
grok = dict(name="grok", **ready)
name_only = dict(grok, state="name_only", label="works by name only")
unsupported = dict(name="cursor", state="not_supported", label="found, not supported yet", checked=None)
signed_out = dict(name="grok", state="not_signed_in", label="not signed in", checked=None)


def page_for(context, file, answers, size):
    page = context.new_page()
    page.set_viewport_size(dict(width=size[0], height=size[1]))
    page.set_default_timeout(5000)
    page.add_init_script(catalog + """
      window.sent = [];
      window.data = %s;
      window.listeners = {};
      window.__TAURI__ = {event:{listen:async (key,fn)=>{listeners[key]=fn}},core:{invoke:async (name,args) => {
        sent.push([name,args]);
        if (name === 'offer_accept' && window.error) throw error;
        if (name === 'offer_close' || name === 'offer_accept') data.offer_snapshot = null;
        return data[name] ?? null;
      }}};
    """ % json.dumps(answers))
    page.goto((pictures["SITE"] / file).as_uri())
    return page


def capture(page, name):
    assert page.evaluate("""() => [...document.querySelectorAll('main, .sheet, .cfg-provider')]
        .every(el => el.scrollWidth <= el.clientWidth + 1)""")
    if shots:
        shots.mkdir(parents=True, exist_ok=True)
        theme = page.evaluate("matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'")
        page.screenshot(path=shots / f"{theme}-{name}.png", animations="disabled")


def setup_page(context, tools):
    snap = pictures["popup"](config)
    profiles = snap["modes"]["all"][:-1]
    setup = dict(first=True, profiles=profiles, suggested="power", current=profiles[1],
                 providers=config["providers"], tools=tools, clis=[],
                 levels=dict(standard=[dict(provider="grok", name="Example backup")]))
    return page_for(context, "onboarding.html", {
        "onboarding_snapshot": setup, "onboarding_check": {"status": "clean", "edits": []}},
        (520, 440))


def setup(context, tools, supported):
    page = setup_page(context, tools)
    assert page.evaluate("providers.includes('grok') && !providers.includes('cursor')")
    expect(page.get_by_role("heading", name="Main")).to_be_visible()
    expect(page.get_by_role("heading", name="Also found")).to_be_visible()
    if codex not in tools:
        expect(page.get_by_text("No main provider found", exact=False)).to_be_visible()
    else:
        expect(page.get_by_role("checkbox", name="Use Codex")).to_be_checked()
    tick = page.get_by_role("checkbox", name="Use Grok")
    if not supported:
        expect(tick).to_have_count(0)
        expect(page.get_by_text("Found, not supported yet")).to_be_visible()
        page.get_by_text("Cursor", exact=True).scroll_into_view_if_needed()
        capture(page, "unsupported")
    else:
        expect(tick).to_be_checked()
        tick.hover()
        capture(page, "both" if codex in tools else "name-only" if name_only in tools else "only")
        if codex in tools:
            page.get_by_role("checkbox", name="Use Codex").focus()
            page.keyboard.press("Tab")
            expect(tick).to_be_focused()
            page.keyboard.press("Space")
            expect(tick).not_to_be_checked()
            page.locator("#next").press("Enter")
            page.locator("#back").press("Enter")
            expect(tick).not_to_be_checked()
    expected = int((grok in tools or name_only in tools) and codex not in tools)
    page.locator("#next").press("Enter")
    page.get_by_text("Who does what").click()
    expect(page.get_by_text("Example backup", exact=True)).to_have_count(expected)
    page.locator("#next").press("Enter")
    expect(page.get_by_text("Example backup", exact=True)).to_have_count(expected)
    page.locator("#next").press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'onboarding_finish')")
    choices = page.evaluate("sent.find(([name]) => name === 'onboarding_finish')[1].providers")
    assert choices == ({"codex": True, **({"grok": False} if supported else {})}
                       if codex in tools else {"grok": True}), choices
    page.close()


def providers(context):
    snap = pictures["popup"](config)
    snap["tools"] = [dict(name="claude", **ready), codex,
                     dict(name="antigravity", state="update_needed", label="update needed",
                          min_version="2.0", checked=None), unsupported,
                     dict(unsupported, name="opencode"), dict(unsupported, name="kimi")]
    page = page_for(context, "index.html", {"snapshot": snap}, (408, 440))
    page.locator("#more").press("Enter")
    expect(page.locator("#focus-offer")).to_be_hidden()
    page.keyboard.press("Escape")
    page.locator("#config").press("Enter")
    page.locator('[data-key="providers"]').press("Enter")
    expect(page.locator(".cfg-provider")).to_have_count(6)
    expect(page.locator(".cfg-provider").filter(has_text="Cursor")).to_contain_text("Found, not supported yet")
    expect(page.locator(".cfg-provider").filter(has_text="Cursor").locator("button, input")).to_have_count(0)
    expect(page.get_by_text("Update needed", exact=False)).to_contain_text("2.0")
    page.locator('[data-key="enable-codex"]').hover()
    capture(page, "providers")
    page.evaluate("t => accept({...snapshot, tools:[...snapshot.tools.filter(p=>p.name!=='grok'), t]})", signed_out)
    expect(page.get_by_text("Sign in to Grok.", exact=False)).to_be_visible()
    page.get_by_text("Sign in to Grok.", exact=False).scroll_into_view_if_needed()
    capture(page, "sign-in")
    page.set_viewport_size(dict(width=408, height=120))
    page.locator('[data-key="enable-codex"]').focus()
    page.keyboard.press("Tab")
    reserve = page.locator('[data-key="reserve-codex"]')
    expect(reserve).to_be_focused()
    expect(reserve).to_be_in_viewport(ratio=1)
    capture(page, "small")
    page.set_viewport_size(dict(width=408, height=440))
    page.keyboard.press("Escape")
    page.evaluate("accept({...snapshot, has_offer:true})")
    page.locator("#more").press("Enter")
    review = page.locator("#focus-offer")
    expect(review).to_be_focused()
    page.keyboard.press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'focus_offer')")
    page.close()


def advisors(context):
    snap = pictures["popup"](config)
    main = dict(next(p for p in config["providers"] if p["name"] == "codex"), enabled=True)
    backup = dict(config["models"][0], provider="grok", id="backup", name="Example backup")
    snap["config"] = dict(config, providers=[main, dict(main, name="grok")],
                          models=[m for m in config["models"] if m["provider"] == "codex"] + [backup],
                          advisor=dict(enabled=True, automatic=False, who="other_company", normal=[], last_resort=[]))
    page = page_for(context, "index.html", {"snapshot": snap}, (408, 600))
    page.locator("#config").click()
    page.locator('[data-key="advisor"]').click()
    expect(page.get_by_text("With one provider", exact=False)).to_be_visible()
    page.locator('[data-key="add-normal"]').click()
    page.locator('[data-key^="add-pick-"]').first.hover()
    expect(page.get_by_text("Example backup")).to_have_count(0)
    capture(page, "advisors")
    page.close()


def offer(context, button):
    card = dict(kind="provider", provider="grok", state="ready", id="provider:grok", models=["Example <model>"])
    page = page_for(context, "live.html", {"offer_snapshot": card,
                    "live_snapshot": dict(now=pictures["NOW"], groups=[])}, (436, 320))
    expect(page.get_by_text("Add Grok?")).to_be_visible()
    expect(page.locator(".setup")).to_contain_text("xAI")
    expect(page.locator(".setup")).to_contain_text("Example <model>")
    expect(page.locator(".setup model")).to_have_count(0)
    add = page.get_by_role("button", name="Add", exact=True)
    add.hover()
    capture(page, "offer")
    page.get_by_role("button", name="Minimize all").press("Enter")
    expect(page.get_by_role("button", name="Review update")).to_be_visible()
    page.evaluate("listeners['focus-offer']()")
    expect(page.get_by_role("button", name="Ask me later")).to_be_focused()
    page.keyboard.press("Tab")
    page.keyboard.press("Tab")
    expect(add).to_be_focused()
    if button == "Add":
        page.evaluate("window.error = 'Run brew upgrade swarmyard'")
        page.keyboard.press("Enter")
        expect(page.get_by_role("alert")).to_contain_text("brew upgrade swarmyard")
        expect(page.get_by_role("button", name="Ask me later")).to_be_focused()
        capture(page, "upgrade")
        page.evaluate("window.error = null")
        add.press("Enter")
        expect(page.get_by_text("Grok added")).to_be_visible()
        expect(page.get_by_role("button", name="Close", exact=True)).to_be_focused()
        page.evaluate("""() => {
            data.offer_snapshot = {kind:'model', id:'news', name:'New model', company:'Company', why:'Now available.', changes:[]};
            acceptOffer(data.offer_snapshot);
        }""")
        expect(page.get_by_text("Grok added")).to_be_visible()
        page.get_by_role("button", name="Got it").press("Enter")
        expect(page.get_by_text("Company released New model")).to_be_visible()
        expect(page.locator(".notice")).to_have_count(1)
    else:
        for _ in range(1 if button == "Not now" else 2):
            page.keyboard.press("Tab")
        expect(page.get_by_role("button", name=button, exact=True)).to_be_focused()
        page.keyboard.press("Enter")
        expect(page.locator(".notice")).to_have_count(0)
        assert page.evaluate("sent.find(([name]) => name === 'offer_close')[1]") == {
            "id": card["id"], "forGood": button == "No"}
    page.close()


ollama = dict(server="ollama", model="studio/shared:7b")
studio = dict(server="lmstudio", model="studio/shared:7b")
local = dict(name="opencode", **ready, local_models=[ollama, studio])


def local_setup(context, models, selected):
    page = setup_page(context, [dict(local, local_models=models)])
    tick = page.get_by_role("checkbox", name="Use OpenCode")
    expect(tick).to_be_checked()
    expect(page.locator("main")).to_contain_text("on this computer")
    expect(page.locator("main")).to_contain_text("small, read-only jobs")
    expect(page.locator("main")).not_to_contain_text("receive prompts")
    assert not page.evaluate("sent.some(([name]) => name === 'onboarding_finish')")
    menu = page.get_by_role("combobox", name="Local model")
    if len(models) == 1:
        expect(menu).to_have_count(0)
        expect(page.get_by_text("Ollama · " + ollama["model"])).to_be_visible()
        tick.hover()
    else:
        expect(menu).to_have_value("")
        tick.press("Space")
        expect(menu).to_be_disabled()
        tick.press("Space")
        tick.press("Tab")
        expect(menu).to_be_focused()
        if selected:
            # Native menu type-ahead chooses LM Studio.
            menu.press("l")
            expect(menu).to_have_value("1")
            page.locator("#next").press("Enter")
            page.locator("#back").press("Enter")
            expect(menu).to_have_value("1")
        menu.hover()
    capture(page, "local-setup-" + ("one" if len(models) == 1 else "many" if selected else "empty"))
    page.locator("#next").press("Enter")
    page.locator("#next").press("Enter")
    if selected:
        expect(page.locator("main")).to_contain_text(selected["model"])
    else:
        expect(page.locator("main")).not_to_contain_text("OpenCode")
    page.locator("#next").press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'onboarding_finish')")
    answer = page.evaluate("sent.find(([name]) => name === 'onboarding_finish')[1].providers")
    assert answer == ({"opencode": selected} if selected else {}), answer
    page.close()


def local_beside_cloud(context):
    page = setup_page(context, [codex, grok, local])
    expect(page.locator("main")).to_contain_text("Only the checked cloud providers")
    expect(page.locator("main")).not_to_contain_text("companies behind the checked providers")
    tick = page.get_by_role("checkbox", name="Use OpenCode")
    tick.press("Space")
    page.set_viewport_size(dict(width=576, height=740))
    tick.hover()
    capture(page, "local-skipped")
    for _ in range(3):
        page.locator("#next").press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'onboarding_finish')")
    answer = page.evaluate("sent.find(([name]) => name === 'onboarding_finish')[1].providers")
    assert answer == {"codex": True, "grok": True, "opencode": False}, answer
    page.close()


def local_offer(context, models, selected):
    card = dict(kind="provider", provider="opencode", state="ready", id="provider:opencode",
                models=[], local_models=models)
    page = page_for(context, "live.html", {"offer_snapshot": card,
                    "live_snapshot": dict(now=pictures["NOW"], groups=[])}, (436, 320))
    expect(page.get_by_text("Add OpenCode?")).to_be_visible()
    body = page.locator(".setup")
    for words in ["on this computer", "other providers first", "small, read-only jobs"]:
        expect(body).to_contain_text(words)
    for words in ["receive", "project files", "Anomaly", "quota"]:
        expect(body).not_to_contain_text(words)
    add = page.get_by_role("button", name="Add", exact=True)
    menu = page.get_by_role("combobox", name="Local model")
    if len(models) == 1:
        expect(menu).to_have_count(0)
        expect(body).to_contain_text("Ollama · " + ollama["model"])
        expect(add).to_be_enabled()
        add.hover()
    else:
        expect(add).to_be_disabled()
        expect(menu).to_have_value("")
        if selected:
            # Native menu type-ahead chooses LM Studio.
            menu.press("l")
            expect(add).to_be_enabled()
            # A background refresh must preserve the server, not the list index.
            page.evaluate("acceptOffer({...offer, local_models: [...offer.local_models].reverse()})")
            expect(menu).to_have_value("0")
            expect(menu.locator("option:checked")).to_contain_text("LM Studio")
    capture(page, "local-offer-" + ("one" if len(models) == 1 else "many" if selected else "empty"))
    if selected and len(models) > 1:
        page.set_viewport_size(dict(width=360, height=260))
        add.hover()
        capture(page, "local-offer-small")
    assert not page.evaluate("sent.some(([name]) => name === 'offer_accept')")
    if selected:
        add.press("Enter")
        expect(page.get_by_text("OpenCode added")).to_be_visible()
        assert page.evaluate("sent.find(([name]) => name === 'offer_accept')[1]") == {
            "id": card["id"], "selected": selected}
    else:
        page.get_by_role("button", name="Not now").press("Enter")
        expect(body).to_have_count(0)
        assert not page.evaluate("sent.some(([name]) => name === 'offer_accept')")
    page.close()


def local_unavailable(context, case, note):
    tool = dict(name="opencode", state="ready", label="ready", checked=None, note=note)
    page = setup_page(context, [tool])
    expect(page.get_by_text(note)).to_be_visible()
    expect(page.get_by_role("checkbox", name="Use OpenCode")).to_have_count(0)
    expect(page.get_by_role("combobox", name="Local model")).to_have_count(0)
    page.close()
    snap = pictures["popup"](config)
    snap["tools"] = [tool]
    page = page_for(context, "index.html", {"snapshot": snap}, (408, 440))
    page.locator("#config").press("Enter")
    page.locator('[data-key="providers"]').press("Enter")
    row = page.locator(".cfg-provider").filter(has_text="OpenCode")
    expect(row).to_contain_text(note)
    expect(row.locator("button, input, select")).to_have_count(0)
    expect(page.locator('[data-key="choose-providers"]')).to_have_count(0)
    row.scroll_into_view_if_needed()
    capture(page, case)
    page.close()


def local_editor(context):
    snap = pictures["popup"](config)
    provider = dict(name="opencode", server="ollama", installed=True, enabled=True,
                    default_quotas=[], quota_choices=[], reserve=0)
    model = dict(id="custom", provider="opencode", cli_model_id=ollama["model"], name=ollama["model"],
                 efforts=[], quotas=[], used_by=["level:light"], use="tasks")
    levels = [dict(t, entries=[*t["entries"], dict(model=model["id"])]) if t["level"] == "light" else t
              for t in config["levels"]]
    snap["config"] = dict(config, providers=[*config["providers"], provider],
                          models=[*config["models"], model], levels=levels)
    snap["tools"] = [dict(local, current=ollama)]
    page = page_for(context, "index.html", {"snapshot": snap}, (408, 440))
    page.locator("#config").press("Enter")
    page.locator('[data-key="providers"]').press("Enter")
    expect(page.locator('[data-key="reserve-opencode"]')).to_have_count(0)
    page.locator('[data-key="local-opencode"]').hover()
    capture(page, "local-provider")
    page.locator('[data-key="local-opencode"]').press("Enter")
    menu = page.get_by_role("combobox", name="Local model")
    expect(menu).to_have_value("0")
    save = page.locator('[data-key="save-model"]')
    expect(save).to_be_disabled()
    menu.press("l")
    expect(save).to_be_enabled()
    save.hover()
    capture(page, "local-editor")
    save.press("Enter")
    page.wait_for_function("sent.some(([name]) => name === 'edit_config')")
    assert page.evaluate("sent.find(([name]) => name === 'edit_config')[1].edit") == {
        "op": "add_provider", "provider": "opencode", **studio}
    page.locator('[data-key="local-opencode"]').press("Enter")
    page.locator('[data-key="remove-model"]').press("Enter")
    page.locator("#confirm").press("Enter")
    expect(page.locator("#save-message")).to_contain_text("OpenCode removed")
    assert page.evaluate("sent.filter(([name]) => name === 'edit_config')[1][1].edit") == {
        "op": "remove_provider", "provider": "opencode"}
    page.close()


reader = dict(provider="codex", label="Example <model>", cli_model_id="example")
needs_update = dict(cli="codex", state="out_of_date", changes=["Update skills"], notes=[])
proposal = dict(file="~/.codex/AGENTS.md", before="Keep <b>my rule</b>.",
                after="Keep <i>my rule</i>.\nAsk first.", reasons=["Respect your <em>approval</em> rule."])
pending = dict(id=19, proposals=[proposal, dict(proposal, file="~/.agents/INSTRUCTIONS.md",
                                               before="", after="A" * 550)], plain=[])
review_result = dict(review=pending, notices=[])
unchanged = "Left your customised section unchanged because it could not be checked."
done_result = dict(review=None, notices=["Kept your instructions in the sections you reviewed."])


def check_changes(page):
    changes = page.get_by_role("region", name="Proposed changes")
    expect(changes).to_be_visible()
    expect(changes.locator(".change")).to_have_count(2)
    expect(changes.locator("dd").first).to_have_text(proposal["before"])
    expect(changes.locator("dd").nth(1)).to_have_text(proposal["after"])
    expect(changes.locator(".change").first).to_contain_text(proposal["reasons"][0])
    expect(changes.locator("b, i, em")).to_have_count(0)
    expect(changes).to_contain_text("No Swarmyard section yet.")
    assert changes.evaluate("el => el.scrollWidth <= el.clientWidth + 1")
    return changes


def live_update(context):
    card = dict(key="update", fresh=False, clis=[needs_update], picker=reader)
    live = dict(now=pictures["NOW"], groups=[])
    page = page_for(context, "live.html", dict(setup_snapshot=card, live_snapshot=live), (436, 600))
    expect(page.locator(".setup")).to_contain_text("Example <model> via Codex (OpenAI)")
    expect(page.locator(".setup model")).to_have_count(0)
    assert not page.evaluate("sent.some(([name]) => name === 'sync_clis')")
    capture(page, "live-update")
    page.get_by_text("What changes?").click()
    assert page.evaluate("sent.some(([name]) => name === 'setup_open')")
    page.evaluate("""() => {
      const invoke = bridge.core.invoke;
      bridge.core.invoke = (name, args) => {
        if (name !== 'sync_clis') return invoke(name, args);
        sent.push([name, args]);
        return new Promise((ok, fail) => { window.complete = ok; window.fail = fail; });
      };
    }""")
    page.get_by_role("button", name="Update", exact=True).press("Enter")
    expect(page.get_by_text("Checking your apps…")).to_be_visible()
    assert page.evaluate("sent.find(([name]) => name === 'sync_clis')[1].action") == dict(kind="prepare", picker=reader)
    page.evaluate("fail('Could not read the file.')")
    expect(page.get_by_role("alert")).to_have_text("Could not read the file.")
    page.get_by_text("Try again").press("Enter")
    page.evaluate("value => complete(value)", review_result)
    changes = check_changes(page)
    expect(changes).to_be_focused()
    capture(page, "live-review")
    page.get_by_role("button", name="Review later in Connected apps").click()
    assert page.evaluate("sent.find(([name]) => name === 'setup_close')[1].key") is None
    assert page.evaluate("sent.filter(([name]) => name === 'sync_clis').length") == 2
    page.evaluate("card => listeners.setup({payload:card})", dict(card, review=pending))
    check_changes(page)
    page.get_by_text("Apply", exact=True).press("Enter")
    expect(page.get_by_text("Saving your choice…")).to_be_visible()
    assert page.evaluate("sent.filter(([name]) => name === 'sync_clis').at(-1)[1].action") == dict(kind="apply", id=19)
    page.evaluate("""() => {
        listeners.setup({payload:{...setup, review:null}});
        fail("The instructions changed. Review them again.");
    }""")
    expect(page.get_by_text("Try again")).to_be_visible()
    expect(page.get_by_role("region", name="Proposed changes")).to_have_count(0)
    page.get_by_text("Try again").press("Enter")
    assert page.evaluate("sent.filter(([name]) => name === 'sync_clis').at(-1)[1].action.kind") == "prepare"
    page.evaluate("listeners.setup({payload:null}); complete({review:null, notices:[]})")
    expect(page.get_by_text("Swarmyard is ready")).to_be_visible()
    page.close()

    page = page_for(context, "live.html", dict(setup_snapshot=dict(card, picker=None), live_snapshot=live,
                    sync_clis=dict(review=None, notices=[unchanged])), (436, 600))
    expect(page.locator(".setup")).to_contain_text("No model is free")
    page.get_by_role("button", name="Update", exact=True).press("Enter")
    expect(page.get_by_text(unchanged)).to_be_visible()
    expect(page.get_by_text("Try again")).to_be_visible()
    capture(page, "live-unchecked")
    page.close()


def connected_update(context):
    snap = pictures["popup"](config)
    snap["swarm"].update(picker=reader, clis=[needs_update, dict(needs_update, cli="claude")])
    result = dict(review_result, review=dict(pending, cli="codex"))
    page = page_for(context, "index.html", dict(snapshot=snap, sync_clis=result), (408, 600))
    page.wait_for_function("listeners['open-setup'] && !!snapshot")
    page.evaluate("listeners['open-setup']()")
    expect(page.locator(".run-setup")).to_contain_text("Example <model> via Codex (OpenAI)")
    page.locator('[data-key="cli-codex"]').click()
    page.locator('[data-key="sync-codex"]').press("Enter")
    changes = check_changes(page)
    expect(changes).to_be_focused()
    assert page.evaluate("sent.find(([name]) => name === 'sync_clis')[1].cli") == "codex"
    expect(page.get_by_text("Review your instructions", exact=True)).to_be_in_viewport()
    capture(page, "connected-review")
    page.evaluate("value => {data.sync_clis = value}", done_result)
    page.get_by_text("Keep mine", exact=True).press("Enter")
    expect(page.get_by_text(done_result["notices"][0])).to_be_visible()
    assert page.evaluate("sent.filter(([name]) => name === 'sync_clis').at(-1)[1].action") == dict(kind="keep", id=19)
    page.close()


def welcome_update(context):
    page = setup_page(context, [codex])
    page.evaluate("""([cli, reader, result]) => {
        Object.assign(data.onboarding_snapshot, {picker:reader, clis:[cli]});
        data.onboarding_finish = result;
        data.onboarding_check = {status:"conflicts", edits:[
            {file:"~/rules", old:"Old <rule>", new:"New <rule>", why:"Honour the user's choice."}]};
        return load();
    }""", [needs_update, reader, review_result])
    expect(page.locator(".check")).to_contain_text("Example <model> via Codex (OpenAI)")
    assert not page.evaluate("sent.some(([name]) => name === 'onboarding_check')")
    page.get_by_text("Check instructions", exact=True).click()
    assert page.evaluate("sent.find(([name]) => name === 'onboarding_check')[1].picker") == reader
    expect(page.locator(".check")).to_contain_text("0 of 1 change selected")
    page.locator('[data-key="review"]').press("Enter")
    expect(page.get_by_role("switch")).not_to_be_checked()
    expect(page.locator(".change dd").first).to_have_text("Old <rule>")
    expect(page.locator(".change rule")).to_have_count(0)
    expect(page.locator(".backup + .hint")).to_contain_text("Example <model> via Codex (OpenAI)")
    page.keyboard.press("Escape")
    for _ in range(2):
        page.locator("#next").press("Enter")
    expect(page.locator(".hero")).to_contain_text("Example <model> via Codex (OpenAI)")
    page.locator("#next").press("Enter")
    check_changes(page)
    assert page.evaluate("sent.find(([name]) => name === 'onboarding_finish')[1].instructions.edits") == []
    expect(page.locator("#next")).to_have_text("Apply")
    page.evaluate("listeners.onboarding()")
    page.locator(".instruction-review").press("Enter")
    assert page.evaluate("sent.filter(([name]) => name === 'onboarding_finish').length") == 1
    capture(page, "welcome-review")
    page.evaluate("value => {data.onboarding_finish = value}", done_result)
    page.get_by_role("button", name="Keep mine").press("Enter")
    expect(page.locator("#next")).to_have_text("Done")
    expect(page.get_by_text(done_result["notices"][0])).to_be_visible()
    assert page.evaluate("sent.filter(([name]) => name === 'onboarding_finish').at(-1)[1].instructions.action") == dict(kind="keep", id=19)
    page.close()


def queued_offer(context):
    news = dict(kind="model", id="news", name="New model", company="Company", why="Now available.", changes=[])
    group = pictures["swarm"](config, 1, "running")
    page = page_for(context, "live.html", {
        "offer_snapshot": news, "setup_snapshot": dict(fresh=True, clis=[]),
        "modes_snapshot": dict(notices=[dict(kind="burn_ended", id=1, to="power")]),
        "live_snapshot": dict(now=pictures["NOW"], groups=[group])}, (436, 600))
    for heading in ("Connect your coding apps", "Burn has ended"):
        expect(page.get_by_text(heading)).to_be_visible()
        page.evaluate("document.activeElement.blur(); listeners['focus-offer']()")
        page.wait_for_function("!drawing")
        expect(page.locator(".notice button:focus")).to_have_count(0)
        page.locator(".notice .close").click()
    title = page.get_by_text("Company released New model")
    expect(title).to_be_visible()
    page.evaluate("listeners['focus-offer']()")
    expect(page.locator("[data-offer] .close")).to_be_focused()
    page.get_by_role("button", name="Turn off card").click()
    expect(page.get_by_role("dialog")).to_be_visible()
    page.keyboard.press("Escape")
    expect(page.get_by_role("dialog")).to_be_hidden()
    expect(title).to_be_visible()
    assert not page.evaluate("sent.some(([name]) => name === 'offer_close')")
    page.keyboard.press("Escape")
    expect(title).to_be_hidden()
    assert page.evaluate("sent.find(([name]) => name === 'offer_close')[1].forGood")
    page.close()


if __name__ == "__main__":
    with sync_playwright() as playwright:
        browser = playwright.chromium.launch(channel="chrome", args=["--allow-file-access-from-files"])
        for scheme in ("light", "dark"):
            context = browser.new_context(color_scheme=scheme, reduced_motion="reduce")
            live_update(context)
            connected_update(context)
            welcome_update(context)
            setup(context, [codex, unsupported], False)
            setup(context, [codex, grok], True)
            setup(context, [grok], True)
            setup(context, [name_only], True)
            providers(context)
            for models, selected in [([ollama], ollama), ([ollama, studio], None), ([ollama, studio], studio)]:
                local_setup(context, models, selected)
                local_offer(context, models, selected)
            local_beside_cloud(context)
            local_unavailable(context, "embedding", "Embedding models cannot chat. Choose a chat model.")
            local_unavailable(context, "cloud", "This model runs in the cloud. Choose one that runs on this computer.")
            local_unavailable(context, "off", "Ollama and LM Studio are not running")
            local_editor(context)
            advisors(context)
            queued_offer(context)
            for button in ("Not now", "No", "Add"):
                offer(context, button)
            context.close()
        browser.close()
