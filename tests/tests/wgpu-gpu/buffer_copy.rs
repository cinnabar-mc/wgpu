//! Tests for buffer copy validation.

use wgpu::BufferAddress;

use wgpu_test::{
    apply, fail_if, gpu_test, GpuTestConfiguration, GpuTestInitializer, TestParameters,
};

pub fn all_tests(vec: &mut Vec<GpuTestInitializer>) {
    vec.push(COPY_ALIGNMENT);
    vec.push(MIXED_QUEUE_WRITES);
}

#[apply(gpu_test!)]
static MIXED_QUEUE_WRITES: GpuTestConfiguration =
    GpuTestConfiguration::new().run_async(|ctx| async move {
        let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            size: 65544,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            ..BUFFER_DESCRIPTOR
        });
        ctx.queue.write_buffer(&buffer, 0, &[1; 4]);
        ctx.queue.write_buffer(&buffer, 0, &vec![2; 65540]);
        ctx.queue.write_buffer(&buffer, 4, &vec![3; 65536]);
        {
            let mut view = ctx
                .queue
                .write_buffer_with(&buffer, 8, wgpu::BufferSize::new(8).unwrap())
                .unwrap();
            view.slice(..4).copy_from_slice(&[4; 4]);
            view.slice(4..).copy_from_slice(&[5; 4]);
        }
        ctx.queue.submit([]);
        let slice = buffer.slice(..);
        slice.map_async(wgpu::MapMode::Read, |result| result.unwrap());
        ctx.async_poll(wgpu::PollType::wait_indefinitely())
            .await
            .unwrap();
        let data = slice.get_mapped_range().unwrap();
        assert_eq!(&data[..4], &[2; 4]);
        assert_eq!(&data[4..8], &[3; 4]);
        assert_eq!(&data[8..12], &[4; 4]);
        assert_eq!(&data[12..16], &[5; 4]);
        assert!(data[16..65540].iter().all(|&byte| byte == 3));
        assert_eq!(&data[65540..], &[0; 4]);
    });

fn try_copy(
    ctx: &wgpu_test::TestingContext,
    offset: BufferAddress,
    size: BufferAddress,
    error_message: Option<&'static str>,
) {
    let buffer = ctx.device.create_buffer(&BUFFER_DESCRIPTOR);
    let data = vec![255; size as usize];

    fail_if(
        &ctx.device,
        error_message.is_some(),
        || ctx.queue.write_buffer(&buffer, offset, &data),
        error_message,
    );
}

#[apply(gpu_test!)]
static COPY_ALIGNMENT: GpuTestConfiguration = GpuTestConfiguration::new()
    .parameters(TestParameters::default().enable_noop())
    .run_sync(|ctx| {
        try_copy(&ctx, 0, 0, None);
        try_copy(
            &ctx,
            4,
            16 + 1,
            Some("copy size 17 does not respect `copy_buffer_alignment`"),
        );
        try_copy(
            &ctx,
            64,
            20 + 2,
            Some("copy size 22 does not respect `copy_buffer_alignment`"),
        );
        try_copy(
            &ctx,
            256,
            44 + 3,
            Some("copy size 47 does not respect `copy_buffer_alignment`"),
        );
        try_copy(&ctx, 1024, 8 + 4, None);

        try_copy(&ctx, 0, 4, None);
        try_copy(
            &ctx,
            4 + 1,
            8,
            Some("buffer offset 5 is not aligned to block size or `copy_buffer_alignment`"),
        );
        try_copy(
            &ctx,
            64 + 2,
            12,
            Some("buffer offset 66 is not aligned to block size or `copy_buffer_alignment`"),
        );
        try_copy(
            &ctx,
            256 + 3,
            16,
            Some("buffer offset 259 is not aligned to block size or `copy_buffer_alignment`"),
        );
        try_copy(&ctx, 1024 + 4, 4, None);
    });

const BUFFER_SIZE: BufferAddress = 1234;

const BUFFER_DESCRIPTOR: wgpu::BufferDescriptor = wgpu::BufferDescriptor {
    label: None,
    size: BUFFER_SIZE,
    usage: wgpu::BufferUsages::COPY_SRC.union(wgpu::BufferUsages::COPY_DST),
    mapped_at_creation: false,
};
