This is a mashup of the examples/wifi/embassy_sntp/src/main.rs from esp-hal and the 
examples/esp32/src/bin/ble_bas_peripheral.rs from the trouble-host repo

This is a simple attempt to simulate what I am trying to do.
- bring up wifi and scan for some APs
- bring up BLE, advertise and wait for connection
- send AP list, and receve an AP SSID and Password from BLE connection (this part i am simulating by just sending it when something connects)
- Configure WIFI with SSID and Password, then have it connect.

base project generated using 
`esp-generate --chip esp32 -o unstable-hal -o alloc -o embassy -o ble-trouble -o wifi -o stack-smashing-protection -o defmt -o esp-backtrace -o helix -o vscode -o zed `

