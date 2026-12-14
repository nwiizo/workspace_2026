//! Return "no device" for probes unrelated to the console and vsock.
macro_rules! devices {
    ($($name:ident($($arg:ty),*) $(-> $result:ty)? = $value:expr;)*) => {
        $(fn $name(&mut self, $(_: $arg),*) $(-> $result)? { $value })*
    };
}

macro_rules! disabled_devices {
    () => {
        devices! {
            unkernel_wasm_driver_fb_init() -> i64 = -19;
            unkernel_wasm_driver_fb_mode() -> i32 = 0;
            unkernel_wasm_driver_fb_attach(i64, i32, i32, i32, i32) -> i32 = -19;
            unkernel_wasm_driver_virtio_init(i32) -> i32 = 0;
            unkernel_wasm_driver_virtio_features(i32) -> i64 = 0;
            unkernel_wasm_driver_virtio_set_features(i32, i64) -> i32 = 0;
            unkernel_wasm_driver_virtio_config(i32, i32, i64, i32, i32) = ();
            unkernel_wasm_driver_virtio_status(i32, i32) = ();
            unkernel_wasm_driver_virtio_queue_max(i32, i32) -> i32 = 0;
            unkernel_wasm_driver_virtio_queue_set(i32, i32, i32, i64, i64, i64) -> i32 = -19;
            unkernel_wasm_driver_virtio_interrupt(i32) -> i32 = 0;
            unkernel_wasm_driver_virtio_notify(i32, i32) = ();
            unkernel_wasm_driver_serial_init() -> i32 = -19;
            unkernel_wasm_driver_serial_set_signals(i32, i32) = ();
            unkernel_wasm_driver_serial_status(i32) -> i32 = 0;
            unkernel_wasm_driver_serial_read(i32, i64, i32) -> i32 = 0;
            unkernel_wasm_driver_serial_write(i32, i64, i32) -> i32 = -19;
            unkernel_wasm_driver_serial_open(i32) -> i32 = -19;
            unkernel_wasm_driver_serial_close(i32) = ();
            unkernel_wasm_driver_serial_config(i32, i32, i32) = ();
            unkernel_wasm_driver_block_info(i32, i64) -> i32 = -19;
            unkernel_wasm_driver_block_reap() -> i64 = 0;
            unkernel_wasm_driver_block_submit(i64) -> i32 = -19;
            unkernel_wasm_driver_shm_init(i32) -> i32 = -19;
            unkernel_wasm_driver_shm_request(i64, i32) -> i32 = -19;
            unkernel_wasm_driver_shm_reply(i32, i32) = ();
            unkernel_wasm_driver_shm_detach(i32) = ();
            unkernel_wasm_driver_shm_attach(i32, i32, i32, i64, i64, i32) = ();
            unkernel_wasm_driver_net_init(i64) -> i64 = -1;
            unkernel_wasm_driver_net_rx_len() -> i64 = 0;
            unkernel_wasm_driver_net_recv(i64, i64) -> i64 = 0;
            unkernel_wasm_driver_net_send(i64, i64) -> i64 = -1;
            unkernel_wasm_driver_usb_init() -> i32 = -19;
            unkernel_wasm_driver_usb_port(i32) -> i32 = 0;
            unkernel_wasm_driver_usb_cancel(i32) = ();
            unkernel_wasm_driver_usb_port_op(i32, i32) -> i32 = -19;
            unkernel_wasm_driver_usb_reap(i64, i32) -> i32 = 0;
            unkernel_wasm_driver_usb_changed() -> i32 = 0;
            unkernel_wasm_driver_usb_submit(i64) -> i32 = -19;
            unkernel_wasm_driver_input_init() -> i64 = -19;
            unkernel_wasm_driver_input_read(i64, i64) -> i64 = 0;
            unkernel_wasm_driver_input_state(i32) = ();
            unkernel_wasm_driver_camera_init() -> i64 = -19;
            unkernel_wasm_driver_camera_frame(i64, i64, i64, i64) -> i64 = 0;
            unkernel_wasm_driver_camera_stream(i32, i32, i32, i32, i32, i32, i32) = ();
            unkernel_wasm_driver_bt_init() -> i32 = -19;
            unkernel_wasm_driver_bt_status() -> i32 = 0;
            unkernel_wasm_driver_bt_info(i32) -> i32 = -19;
            unkernel_wasm_driver_bt_rx_len(i32) -> i32 = 0;
            unkernel_wasm_driver_bt_recv(i32, i64, i32) -> i32 = 0;
            unkernel_wasm_driver_bt_open(i32) -> i32 = -19;
            unkernel_wasm_driver_bt_close(i32) = ();
            unkernel_wasm_driver_bt_send(i32, i64, i32) -> i32 = -19;
            unkernel_wasm_driver_sound_init() -> i64 = -19;
            unkernel_wasm_driver_sound_capture_event(i32, i32, i32, i32) = ();
            unkernel_wasm_driver_sound_event(i32, i32, i32, i32) = ();
            unkernel_wasm_driver_sound_read(i64, i64) -> i64 = 0;
            unkernel_wasm_driver_sound_write(i64, i64) -> i64 = -19;
            unkernel_kw_host_jit_caps() -> i32 = 0;
            unkernel_kw_host_jit_free(i32) = ();
            unkernel_kw_host_jit_compile(i64, i64, i32, i32) -> i32 = -1;
        }
    };
}
