use std::collections::HashMap;
use std::ptr;
use std::sync::Mutex;

use drm_sys::{
    DRM_EVENT_FLIP_COMPLETE, DRM_MODE_PAGE_FLIP_ASYNC, DRM_MODE_PAGE_FLIP_EVENT, drm_color_lut,
    drm_event, drm_event_vblank,
};
use syscall::{EACCES, EINVAL, Error};

use crate::kms::connector::KmsConnector;
use crate::kms::objects::{KmsObjectId, KmsObjects};
use crate::{DrmHandle, GraphicsAdapter, VtState};

pub(super) fn get_crtc<T: GraphicsAdapter>(
    objects: &mut KmsObjects<T>,
    mut data: redox_ioctl::drm::DrmModeCrtc<'_>,
) -> Result<usize, Error> {
    let crtc = objects.get_crtc(KmsObjectId(data.crtc_id()))?;
    // Don't touch set_connectors, that is only used by MODE_SET_CRTC
    let primary_plane_state = objects
        .get_plane(crtc.primary_plane)
        .unwrap()
        .state
        .lock()
        .unwrap();
    data.set_fb_id(primary_plane_state.fb.as_ref().map_or(0, |fb| fb.id().0));
    data.set_x(primary_plane_state.src_rect.x >> 16);
    data.set_y(primary_plane_state.src_rect.y >> 16);
    data.set_gamma_size(crtc.gamma_size);
    if let Some(mode) = crtc.state.lock().unwrap().mode {
        data.set_mode_valid(1);
        data.set_mode(mode);
    } else {
        data.set_mode_valid(0);
        data.set_mode(Default::default());
    }
    Ok(0)
}

pub(super) fn set_crtc<T: GraphicsAdapter>(
    adapter: &mut T,
    objects: &mut KmsObjects<T>,
    active_vt: usize,
    vts: &mut HashMap<usize, VtState<T>>,
    handle: &mut DrmHandle<T>,
    data: redox_ioctl::drm::DrmModeCrtc<'_>,
) -> Result<usize, Error> {
    let crtc_id = KmsObjectId(data.crtc_id());
    let crtc = objects.get_crtc(crtc_id)?;
    let connector_ids = data
        .set_connectors_ptr()
        .iter()
        .take(data.count_connectors() as usize)
        .map(|&id| KmsObjectId(id))
        .collect::<Vec<KmsObjectId>>();
    let connectors = connector_ids
        .iter()
        .map(|&id| objects.get_connector(id))
        .collect::<Result<Vec<&Mutex<KmsConnector<T>>>, _>>()?;
    let fb = if data.fb_id() != 0 {
        Some(objects.get_framebuffer(KmsObjectId(data.fb_id()))?)
    } else {
        None
    };
    let mode = if data.mode_valid() != 0 {
        Some(data.mode())
    } else {
        None
    };

    let plane = objects.get_plane(crtc.primary_plane)?;
    let vt_state = vts.get_mut(&handle.vt).unwrap();
    let new_crtc_state = &mut vt_state.crtc_state[crtc.crtc_index as usize];
    let new_plane_state = &mut vt_state.plane_state[plane.plane_index as usize];

    for &connector in &connectors {
        let new_connector_state =
            &mut vt_state.connector_state[connector.lock().unwrap().connector_index];
        new_connector_state.crtc_id = crtc_id;
    }
    new_crtc_state.mode = mode;
    new_plane_state.fb = fb;
    new_plane_state.crtc_id = Some(crtc_id);
    if handle.vt == active_vt {
        for &connector in &connectors {
            let mut connector = connector.lock().unwrap();
            connector.state = vt_state.connector_state[connector.connector_index].clone();
            // FIXME adapter.set_connector()?
        }
        adapter.set_crtc(&objects, crtc, new_crtc_state.clone(), &connector_ids)?;
        adapter.set_plane(&objects, plane, new_plane_state.clone(), None)?;
    }

    Ok(0)
}

pub(super) fn set_gamma<T: GraphicsAdapter>(
    adapter: &mut T,
    objects: &mut KmsObjects<T>,
    vts: &mut HashMap<usize, VtState<T>>,
    handle: &mut DrmHandle<T>,
    data: redox_ioctl::drm::DrmModeCrtcLut<'_>,
) -> Result<usize, Error> {
    let crtc = objects.get_crtc(KmsObjectId(data.crtc_id()))?;

    if data.red().len() != crtc.gamma_size as usize
        || data.blue().len() != crtc.gamma_size as usize
        || data.green().len() != crtc.gamma_size as usize
    {
        return Err(Error::new(EINVAL));
    }

    let new_crtc_state = &mut vts.get_mut(&handle.vt).unwrap().crtc_state[crtc.crtc_index as usize];

    let mut gamma_data = vec![
        drm_color_lut {
            red: 0,
            green: 0,
            blue: 0,
            reserved: 0
        };
        crtc.gamma_size as usize
    ]
    .into_boxed_slice();

    for i in 0..crtc.gamma_size as usize {
        gamma_data[i].red = data.red()[i];
        gamma_data[i].green = data.green()[i];
        gamma_data[i].blue = data.blue()[i];
    }

    let gamma_data = unsafe {
        Box::from_raw(ptr::slice_from_raw_parts_mut(
            Box::into_raw(gamma_data).cast::<u8>(),
            crtc.gamma_size as usize * 4 * 2,
        ))
    };

    new_crtc_state.gamma_lut = Some(objects.add_blob(gamma_data.into_vec()));

    let crtc_id = KmsObjectId(data.crtc_id());
    let crtc = objects.get_crtc(crtc_id)?;
    let connectors = objects
        .connector_ids()
        .into_iter()
        .copied()
        .filter(|&connector_id| {
            objects
                .get_connector(connector_id)
                .unwrap()
                .lock()
                .unwrap()
                .state
                .crtc_id
                == crtc_id
        })
        .collect::<Vec<_>>();
    adapter.set_crtc(objects, crtc, new_crtc_state.clone(), &connectors)?;

    Ok(0)
}

pub(super) fn get_gamma<T: GraphicsAdapter>(
    objects: &KmsObjects<T>,
    vts: &HashMap<usize, VtState<T>>,
    handle: &DrmHandle<T>,
    mut data: redox_ioctl::drm::DrmModeCrtcLut<'_>,
) -> Result<usize, Error> {
    let crtc = objects.get_crtc(KmsObjectId(data.crtc_id()))?;
    let size = crtc.gamma_size as usize;
    if data.gamma_size() as usize != size {
        return Err(Error::new(EINVAL));
    }
    let mut red = vec![0u16; size];
    let mut green = vec![0u16; size];
    let mut blue = vec![0u16; size];

    let lut_bytes = vts
        .get(&handle.vt)
        .and_then(|vt| vt.crtc_state.get(crtc.crtc_index as usize))
        .and_then(|st| st.gamma_lut.as_ref())
        .map(|blob| blob.data());

    let stride = size_of::<drm_color_lut>();
    if let Some(bytes) = lut_bytes
        && bytes.len() >= size.saturating_mul(stride)
    {
        for i in 0..size {
            let base = i * stride;
            red[i] = u16::from_ne_bytes([bytes[base], bytes[base + 1]]);
            green[i] = u16::from_ne_bytes([bytes[base + 2], bytes[base + 3]]);
            blue[i] = u16::from_ne_bytes([bytes[base + 4], bytes[base + 5]]);
        }
    } else if size > 1 {
        for i in 0..size {
            let v = ((i * usize::from(u16::MAX)) / (size - 1)) as u16;
            red[i] = v;
            green[i] = v;
            blue[i] = v;
        }
    }

    data.set_red(&red);
    data.set_green(&green);
    data.set_blue(&blue);
    Ok(0)
}

pub(super) fn page_flip<T: GraphicsAdapter>(
    adapter: &mut T,
    objects: &KmsObjects<T>,
    active_vt: usize,
    vts: &mut HashMap<usize, VtState<T>>,
    handle: &mut DrmHandle<T>,
    data: redox_ioctl::drm::DrmModeCrtcPageFlipTarget<'_>,
) -> Result<usize, Error> {
    let allowed_flags = DRM_MODE_PAGE_FLIP_EVENT | DRM_MODE_PAGE_FLIP_ASYNC;
    if (data.flags() & !allowed_flags) != 0 {
        return Err(Error::new(EINVAL));
    }
    if handle.vt != active_vt {
        // Never report a completed flip when this handle's VT is not active on
        // the display adapter.
        return Err(Error::new(EACCES));
    }
    let crtc_id = KmsObjectId(data.crtc_id());
    let crtc = objects.get_crtc(crtc_id)?;
    let fb = objects.get_framebuffer(KmsObjectId(data.fb_id()))?;
    let plane = objects.get_plane(crtc.primary_plane)?;

    let vt_state = vts.get_mut(&handle.vt).ok_or(Error::new(EINVAL))?;
    let crtc_has_mode = vt_state
        .crtc_state
        .get(crtc.crtc_index as usize)
        .is_some_and(|st| st.mode.is_some());
    let crtc_has_connector = vt_state
        .connector_state
        .iter()
        .any(|c| c.crtc_id == crtc_id);
    if !crtc_has_mode || !crtc_has_connector {
        // Reject flips on unconfigured/disabled CRTCs before mutating plane state.
        return Err(Error::new(EINVAL));
    }

    let mut next_plane_state = vt_state.plane_state[plane.plane_index as usize].clone();
    next_plane_state.fb = Some(fb);
    next_plane_state.crtc_id = Some(crtc_id);

    adapter.set_plane(objects, plane, next_plane_state.clone(), None)?;
    vt_state.plane_state[plane.plane_index as usize] = next_plane_state;

    if (data.flags() & DRM_MODE_PAGE_FLIP_EVENT) != 0 {
        // Stamp with CLOCK_MONOTONIC to match `DRM_CAP_TIMESTAMP_MONOTONIC = 1`.
        let (tv_sec, tv_usec) = match libredox::call::clock_gettime(libredox::flag::CLOCK_MONOTONIC)
        {
            Ok(ts) => (ts.tv_sec as u32, (ts.tv_nsec / 1_000) as u32),
            Err(_) => (0, 0),
        };
        handle.push_event(drm_event_vblank {
            base: drm_event {
                type_: DRM_EVENT_FLIP_COMPLETE,
                length: size_of::<drm_event_vblank>() as u32,
            },
            user_data: data.user_data(),
            tv_sec,
            tv_usec,
            sequence: data.sequence(),
            crtc_id: data.crtc_id(),
        });
    }

    Ok(0)
}
