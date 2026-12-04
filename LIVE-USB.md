# OpenAirCare Live: run it from a USB stick

No Linux on your computer? OpenAirCare Live is a USB stick that starts your PC straight into OpenAirCare. Nothing is installed, and your computer's disk is not touched: remove the stick, restart, and Windows is back exactly as it was.

OpenAirCare is not a medical device. Read the safety notice in [README.md](README.md). The app shows it every time the stick starts.

## What you need

- A PC with an Intel or AMD processor (64-bit). Apple Silicon Macs cannot start it, and Intel Macs are untested.
- A USB stick of 2 GB or more. **Everything on it is erased.**
- Bluetooth: the PC's own, or a USB Bluetooth adapter.
- AirPods Pro 2 or AirPods Pro 3, and their case.

## 1. Make the stick

1. Download `openaircare-live-<version>-amd64.iso` from [Releases](https://github.com/brettpreston/OpenAirCare/releases).
2. Write it to the stick with [balenaEtcher](https://etcher.balena.io/) or [Rufus](https://rufus.ie/). If Rufus asks how to write the image, choose **DD Image mode**.

## 2. Start the PC from the stick

1. Shut the PC down and plug in the stick.
2. Switch it on and press the boot-menu key repeatedly until a list of devices appears. Pick the USB stick.

   | Brand | Key |
   |---|---|
   | Dell, Lenovo, Toshiba | F12 |
   | HP | F9, or Esc then F9 |
   | Acer | F12, or F2 |
   | ASUS | F8, or Esc |
   | MSI, Gigabyte | F11, or F12 |
   | Microsoft Surface | hold Volume Down while pressing Power |

   On Windows you can also hold **Shift** while clicking **Restart**, then choose **Use a device**.

3. A menu shows for three seconds. Leave it, or pick an entry:

   - **OpenAirCare**: the normal choice.
   - **OpenAirCare (safe graphics)**: if the screen stays black or the app does not appear.
   - **OpenAirCare (run from RAM)**: loads everything into memory, so the stick can be removed. Needs about 4 GB of memory.

Secure Boot can stay on. No setting in the PC's firmware has to change.

## 3. Pair and connect

The app opens by itself.

1. Read and accept the safety notice.
2. On the **Setup** tab, Bluetooth already shows as done. Put the AirPods in the case, leave the lid open, and hold the button on the back of the case until the light flashes white. Press **Search for AirPods**, then **Pair**.
3. Wear the AirPods, open **Status** and press **Connect**.

The stick remembers nothing, so pairing is needed each time it starts. Your hearing profile is not lost: the AirPods store it themselves, and **Reload from AirPods** on the Audiogram tab reads it back.

## 4. Finish

Press **Shut down** at the bottom of the window, wait for the PC to switch off, and remove the stick.

## Pairing with Windows on the same PC breaks

If these AirPods are also paired with Windows **on the same PC**, that pairing stops working after you use the stick. Both systems use the same Bluetooth adapter, and the AirPods keep one pairing for it.

To fix it, remove the AirPods in Windows Bluetooth settings and pair them again.

Phones, tablets and other computers are not affected. A separate USB Bluetooth adapter used only with the stick avoids the problem.

## Troubleshooting

| Problem | What to do |
|---|---|
| The PC starts Windows instead of the stick | Press the boot-menu key earlier, right after switching on. Write the stick again if it is not in the list. |
| Black screen, or a text screen saying OpenAirCare could not start | Restart and choose **OpenAirCare (safe graphics)**. |
| "No working Bluetooth adapter was found" | Switch Bluetooth on if the PC has a wireless key or switch. Some built-in chips (mostly older Broadcom ones) cannot be supported: plug in a USB Bluetooth adapter. It is picked up by itself. |
| A PC with two Bluetooth adapters uses the wrong one | The Setup tab names the adapter in use. Unplug the one you do not want. |
| The AirPods are not found | The lid stays open and the light flashes white while searching. Hold the case button again and search again. |
| `Connection refused` on the Hearing Health channel | Remove the pairing on the Setup tab and pair again. |
| Windows asks for a BitLocker recovery key afterwards | This only happens when a firmware setting was changed. Put the setting back, or enter the key from your Microsoft account. |
| Text is too small or too large | Tell us the screen size and resolution in an issue. |

For a closer look, **Ctrl+Alt+F2** opens a text console, and **Ctrl+Alt+F1** returns to the app. The session log is `~/openaircare-session.log`.

## What is on the stick

- Debian 13 with a recent kernel, BlueZ, PipeWire and a bare X session. It is based on Debian and is not affiliated with or endorsed by the Debian project.
- OpenAirCare, already allowed to use Bluetooth, with the Bluetooth identity AirPods require (`DeviceID = bluetooth:004C:0000:0000`) set.
- Bluetooth firmware from Intel, Realtek, MediaTek, Qualcomm and Broadcom under those vendors' licences. The licence texts are in `/usr/share/doc`.
- No network software. The stick never goes online.

The release notes list every package and version in the image.

## Build it yourself

On Debian 13, as root, from a checkout of this repository:

```bash
cargo build -p openaircare --release --locked
./collect-resources.sh target/release/resources
live/build.sh --install-deps --binary target/release/openaircare
live/smoke-test.sh openaircare-live-*-amd64.iso
```

`--binary` is the `x86_64` Linux build of the app, and the `resources` directory beside it holds the app's fonts (`--resources` names another place). `live/build.sh --help` lists the options, including `--snapshot` for a rebuild from a fixed set of Debian packages.

The smoke test starts the image in QEMU three ways (UEFI with Secure Boot enforcing Microsoft's keys, plain UEFI, and legacy BIOS) and waits for the app's window. It cannot test Bluetooth. Without KVM the virtual machine is fully emulated: each mode then takes 10 minutes or more and passes once the app's window is created, without waiting for its first frame. On failure it saves a screenshot of the virtual screen beside the ISO.
