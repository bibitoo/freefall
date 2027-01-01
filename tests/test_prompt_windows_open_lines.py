"""windows app client: the planner prompt opens apps with open "Name" and
never suggests the win/Start/ctrl chords that Windows Background refuses.

Background on Windows refuses every key line with ctrl, alt, shift or win in
it (windows_background_chord) and the global shortcuts (win, alt+tab)
besides, so the base prompt's shortcut lines would all be refused and the
planner would plan itself into a stuck loop (observed: click the taskbar,
press return, repeat, "every planned line was refused"). The Windows app
client can open apps by name instead."""

from freefall.brain.prompt import system_prompt


def test_the_windows_app_prompt_opens_apps_by_name():
    p = system_prompt(platform="windows", app_client=True)
    assert 'write open "Name"' in p
    assert 'open "notepad"' in p
    assert "Press win to open Start" not in p
    assert "Use ctrl+c and ctrl+v for the clipboard" not in p
    assert "win+r" in p  # named only to be forbidden


def test_the_open_command_is_in_the_windows_app_prompt_command_list():
    p = system_prompt(platform="windows", app_client=True)
    assert 'open "https://example.com"' in p
    assert 'open "Name"               (open an app or folder' in p


def test_the_windows_terminal_prompt_keeps_its_shortcut_lines():
    p = system_prompt(platform="windows")
    assert "Press win to open Start" in p
    assert "Use ctrl+c and ctrl+v for the clipboard" in p


def test_the_guide_prompt_is_unchanged():
    # guide never acts, so its prompt ignores app_client entirely.
    assert system_prompt(platform="windows", guide=True) == system_prompt(
        platform="windows", app_client=True, guide=True
    )
