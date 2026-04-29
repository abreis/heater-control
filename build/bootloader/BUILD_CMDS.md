```bash
cp -r /root/.espressif/v6.0.1/esp-idf/examples/get-started/hello_world ~/bootloader_c6
cd ~/bootloader_c6

idf.py fullclean

# note: resets sdkconfig
idf.py set-target esp32c6

# set flash size to 64MB for esp3246
idf.py menuconfig

idf.py build bootloader
```
