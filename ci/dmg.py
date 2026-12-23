# Layout do .dmg do Mac (dmgbuild grava o .DS_Store direto, sem precisar do Finder no CI).
# Uso: dmgbuild -s ci/dmg.py -D app="pkg/DVD para MP4.app" -D bg=fundo.png "DVD para MP4" saida.dmg
import os

app = defines["app"]  # noqa: F821 (vem do dmgbuild)
name = os.path.basename(app)
files = [app]
symlinks = {"Applications": "/Applications"}
icon_locations = {name: (165, 190), "Applications": (495, 190)}
hide_extensions = [name]
background = defines["bg"]  # noqa: F821
window_rect = ((200, 120), (660, 400))
default_view = "icon-view"
icon_size = 128
text_size = 14
show_status_bar = show_tab_view = show_toolbar = show_pathbar = show_sidebar = False
format = "UDZO"
