larptown @TAG@ (Windows x64)
============================

What this is
  larptown is a performance branch of LarpCity/larp, an open-source
  compatibility layer (Rust, Direct3D 12) that runs an Xbox Series title on
  Windows. This package is larp.exe built from the larptown sources, with a
  launcher that turns on the performance switches measured on AMD RDNA 2
  cards.

  It has been tested on AMD RDNA 2 only. Other cards may work, slower or
  faster, or not at all.

What you need
  - Your own copy of the game. No game files are in this package, and none
    are offered anywhere by this project.
  - Windows 10/11 x64 with a current graphics driver.
  - The Microsoft Visual C++ 2015-2022 x64 Redistributable:
    https://aka.ms/vs/17/release/vc_redist.x64.exe

How to start
  1. Unpack the zip into a folder of its own (not inside the game folder).
  2. Double-click larptown.bat. The launcher opens:
       Game folder...   the folder that holds game_scarlett_master.exe
       Get FSR          press it once. It fetches AMD's FidelityFX runtime
                        from AMD's public SDK repository and checks each
                        file's SHA-256. FSR is not part of this package and
                        stays under AMD's licence.
       Console          Series S for cards with 8 to 12 GB of memory,
                        Series X for 16 GB or more
       Resolution       lower it for more speed (Series X only; Series S is
                        1080p)
       Render scale     lower it for more speed. On Series S use 0.77 or
                        0.667: 0.5 is blurry at 1080p
       Memory limit     Automatic is right for most; set it lower when other
                        programs need the card's memory
       PLAY
  Without the launcher: get-fsr.bat once, then run-series-s.bat or run.bat.
  The first start rebuilds the pipeline cache once and takes longer.

  run.bat passes its arguments on, for example:
     run.bat -Scale 1.0          native resolution instead of FSR scale 0.5
     run.bat -Console series-s
  The switches run-perf.ps1 sets are described in docs/environment-variables.md
  of the source.

What is in the package
  larp.exe             the program
  shader-replace\      replacement shaders, compiled from shaders/replace
  D3D12\               Microsoft's Direct3D 12 Agility SDK runtime
                       (NuGet package Microsoft.Direct3D.D3D12 @AGILITY@,
                       redistributed under Microsoft's licence, see
                       D3D12\LICENSE.txt)
  larptown.bat         opens the launcher (launcher.ps1)
  run.bat              starts run-perf.ps1 (Series X mode)
  run-series-s.bat     the same in Series S mode
  get-fsr.bat          starts get-fsr.ps1
  run-perf.ps1         sets the performance switches and starts larp.exe
  get-fsr.ps1          fetches AMD's FSR runtime (optional)
  LICENSE              GNU General Public License, version 3

Licence and source
  larp.exe and the scripts are free software under the GNU General Public
  License, version 3 or (at your option) any later version; see LICENSE.
  They come with no warranty.
  The exact source of this build:
     @SOURCE@
  (commit @COMMIT@)
