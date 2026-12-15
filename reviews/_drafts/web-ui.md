# Dingo Web UI — Denetim Taslağı (read-only)

- Kapsam: `crates/dingo-cli/src/web/index.html` (13.660 satır), `crates/dingo-cli/src/web.rs`, `crates/dingo-core/src/server.rs`.
- Baz commit: `53928d8` (index.html bu commit'te değişmedi; satırlar `442e516` ile aynı).
- Yöntem: her bulgu `grep -n` / `sed -n` ile satır düzeyinde doğrulandı. Uygulama kodu değiştirilmedi.
- Varsayılan adres: `http://127.0.0.1:7878` (`web.rs:53`).
- Tür: `Kod` = kaynakta satır kanıtı yeterli; `Tarayıcı` = canlı tekrar adımı gerekli.
- 30 aday bulgu; hiçbiri düzeltilmedi, hiçbiri "kesin exploit" iddiası taşımıyor.

---

## 1. Yıkıcı / yayılmacı işlemler

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-01 · Kod · `index.html:6363-6367`, `9997-10001`; `server.rs:3399-3407` | Başlıktaki **Merge** tek tıkla çalışıyor: onay yok, hangi base branch'e kaç commit gideceği, çakışma olup olmadığı gösterilmiyor. Daha kötüsü, Diff sekmesindeki **Approve/Reject** (`7186-7197`) merge'i bağlamıyor; sunucu yalnızca `status` kontrol ediyor (`server.rs:3399`). Kullanıcı "onayladım" sanıp reddettiği hunk'ları merge ediyor. | Merge'ten önce özet modalı: base branch, commit listesi, +/−, çakışma ve review özeti; Merge ikinci adım olsun. Kabul: `ready_for_merge` bir run'da Merge → modal açılmalı, onaylanmadan git değişmemeli; reddedilmiş hunk varken uyarı çıkmalı. |
| WEB-02 · Kod · `index.html:10747-10771`, `10848-10880` (özellikle `10864`) | Merge Queue toplu birleştirme: "Merge N branches" tek tıkla uygulanıyor. Sıra, squash, dal başına diff ve çakışma riski yok; `squash:false` sabit. Modal açıkken backdrop'a tıklama seçimi kapatıyor. | Seçim özeti + sıralı plan + dal başına +/− ve verify sonucu; uygulamadan önce ikinci onay. Kabul: 3 dal seçilip Merge'e basılınca önce plan görünmeli; iptal edilirse hiçbir branch değişmemeli. |
| WEB-03 · Kod · `index.html:4579-4615` (`4581`, `4589-4595`) | Kuyruktaki **Send now** önce çalışan görevi `POST /cancel` ile iptal ediyor; etiket bunu söylemiyor. Kullanıcı mesajı öne almak isterken çalışan işi durduruyor; onay ve geri alma yok. | Etiket "Stop current run and send now" + onay; ya da yalnızca sıradaki mesajı öne al. Kabul: busy run'da Send now → onay istenmeli, reddedilirse run kesintisiz sürmeli. |
| WEB-04 · Kod · `index.html:7717-7730`, `10009-10013` | Checkpoints'te **Rewind here** tek tıkla worktree'yi geri sarıyor; sonraki commit'ler/değişiklikler kayboluyor. Hangi dosyaların gideceği, kaç commit'in düşeceği gösterilmiyor. | Önizleme (kaybolacak commit/dosya sayısı) + yazılı onay; Rewind ikinci adım. Kabul: 3 checkpoint'li run'da 1.'ye rewind → önce kayıp listesi; iptal → HEAD değişmemeli. |
| WEB-05 · Kod · `index.html:6399`, `10026-10029`; `web.rs:2867-2878` | Silme `window.confirm('Delete session "…"?')`: yalnızca ad soruyor. Worktree/branch kalıyor mu, kuyruk/draft ne oluyor, `force:false` ne demek belirsiz. Native dialog bağlam vermiyor, uygulama içi modallarla tutarsız. | Uygulama içi modal: silinecek worktree yolu, branch, kuyruktaki mesaj sayısı, "geri alınamaz" uyarısı, ad yazarak onay. Kabul: kirli worktree'li run silinirken modal tam kapsamı listelemeli; iptal → hiçbir şey silinmemeli. |
| WEB-06 · Kod · `index.html:12331-12390` (`12344-12348`, `12360`) | **Run Goal Loop** tek tıkla otonom döngü başlatıyor; varsayılan 5 tur, maliyet/süre üst sınırı, doğrulama başarısız olursa ne olacağı ve hangi dizinde çalışacağı yazmıyor. "Start Goal" onay yerine geçiyor. | Tur sayısı, tahmini maliyet, çalışma dizini, verify komutu ve durma koşullarını özetle; ilk tur için ayrı onay. Kabul: varsayılanla başlat → önce özet modalı; iptal → run oluşmamalı. |

---

## 2. Durum görünürlüğü

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-07 · Kod · `index.html:3523-3529`, `3790`, `6670-6673` | Filtre **Active** dört durumu (queued/running/verifying/reviewing) tek kutuya atıyor; "Queued" için filtre yok. Başlık ve satır ipucu ham durum kodunu gösteriyor ("verifying", "reviewing"); yalnızca `ready_for_merge` özel etiketli. Kullanıcı "bekliyor" ile "çalışıyor"u ayıramıyor, "verifying"in ne beklediğini bilmiyor. | Durum başına ayrı filtre ve tek sözlükten etiket; "doğrulama çalışıyor" / "review bekliyor" gibi açıklama. Kabul: dört durumlu dört run ayrı ayrı filtrelenebilmeli, etiketler aynı kaynaktan gelmeli. |
| WEB-08 · Kod · `index.html:459-470`, `586-590`, `4025-4033` | Durum ağırlıklı olarak renkli nokta: `queued` ve `cancelled` aynı gri, `verifying` ve `reviewing` aynı amber. `running` için animasyon/nabız yok (yalnızca onay rozetinde var, `501-508`); geçen süre de yok. Renk körü kullanıcı ve hızlı bakışta ayrım kayboluyor. | Nokta + kısa metin/ikon, running için yavaş pulse, süre ("12m"). Kabul: queued ile cancelled yan yana metin/ikonla ayrılmalı; ekran okuyucu durumu ve süreyi okumalı. |
| WEB-09 · Kod · `index.html:3542`, `5165-5205` | Onay barı `role=region`; `aria-live` yok. Yeni onay isteği ekran okuyucuya duyurulmuyor, approve/deny sonrası satır sessizce kayboluyor. Butonlar tıklamada kilitlenmiyor → çift POST riski. | `role=status`/`aria-live=polite` özet ("2 onay bekliyor: bash"), tıklamada butonu kilitle, sonucu duyur. Kabul: yeni onay gelince SR duyurmalı; çift tık tek istek üretmeli. |

---

## 3. Sessiz hata, eski veri, yarış koşulları

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-10 · Kod · `index.html:8010-8022`, `8027-8031` | `loadMemory` hatayı `catch {}` ile yutuyor ve hiçbir durum render etmiyor. İlk yüklemede pane boş kalıyor (ne hata ne "kayıt yok"); sonraki yenilemede eski liste hatasız gibi duruyor. `renderMemory`'deki *"No memories found for this project."* ise arama sonucu boşken de aynı metni veriyor. | Hata durumu + "Yeniden dene"; eski veriyi "güncel değil" işaretle; boş metinde aktif filtreyi yaz. Kabul: `/api/memory` 500 dönerken "yüklenemedi + retry" görünmeli, boş pane görünmemeli. |
| WEB-11 · Kod · `index.html:5087`, `5101-5104`, `7424-7426`, `8970-8975` | Dört yükleme sessizce yutuluyor: config (worker/rol listesi), provider listesi, maintenance, workflow graph. Provider 500 → "model yok" gibi; maintenance 500 → "kontrol yok" gibi; graph 500 → boş panel. Hata ile boşluk ayırt edilemiyor. | Her yükleme için hata durumu + son başarılı zaman; "bilinmiyor" ≠ "boş". Kabul: `/api/maintenance` 500 → hata kartı; provider 500 → drawer'da hata satırı; graph 500 → "yüklenemedi". |
| WEB-12 · Kod · `index.html:7775-7800`, `7916-7927`, `5140-5147`, `12491`, `12562-12570` | Kapsam (This project / All projects) değişince eski `costData` ekranda kalıyor; yeni veri gelene kadar eski rakamlar yeni kapsam etiketiyle görünüyor. Poll hatasında `pendingApprovals` temizlenmiyor: offline'da ölü onaylar duruyor, Approve hata veriyor. 2 sn sabit polling, backoff yok. | Kapsam değişiminde veriyi temizle + iskelet; poll hatasında onayları "doğrulanamadı" işaretle; üstel backoff + jitter. Kabul: All projects'a geçince eski rakam görünmemeli; sunucu durunca onaylar "güncel değil" demeli; 60 sn kesintide istek sıklığı artmalı. |

---

## 4. Klavye

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-13 · Kod · `index.html:5468-5474`, `5385-5400`, `13327` | Satırlarda roving tabindex yalnızca seçili run'a `0` veriyor. Seçili run filtreyle gizlenince görünen tüm satırlar `-1` oluyor → Tab listeyi tamamen atlıyor, satır seçimi yalnızca fareyle kalıyor. Ok tuşu alternatifi de odak bir `input/select` üzerindeyken devre dışı (`13327`), yani filtre kutusundan sonra klavyeyle seçim yolu yok. | Görünür ilk satıra `0` ver; tree için gerçek roving tabindex veya `aria-activedescendant`. Kabul: A seçili + "Failed" filtresiyle yalnız B görünürken Tab listeye girmeli ve odak B'de görünmeli. |
| WEB-14 · Kod · `index.html:13283-13304`, `3538`, `3706` | Sütun ayırıcıları `role=separator` ama `tabindex`, klavye ve `aria-valuenow/min/max` yok; yalnızca `mousedown/mousemove`. Klavye kullanıcısı panel genişliğini değiştiremiyor. | `tabindex=0`, ArrowLeft/Right, Home/End, `aria-valuenow`, çift tıkla sıfırla. Kabul: resizer'a Tab → odaklanmalı; ok tuşu genişliği değiştirmeli; SR yeni değeri okumalı. |
| WEB-15 · Kod · `index.html:13306-13308`, `10688-10724`, `11222` | Backdrop'a tıklama modalı kapatıyor: workflow formunda metni seçip dışarı sürükleyince tüm form kayboluyor (taslak yok). Workflow → Goal geçişi aynı `#modal-box`'ı yeniden kuruyor; kapanışta odak silinmiş öğeye dönmeye çalışıp `body`'ye düşüyor. | Yalnızca Esc/kapat butonu kapatsın (kirli formda onay); modal yığını ve odak dönüş hedefini yığın olarak tut. Kabul: form dolu iken backdrop'a tıkla → kapanmamalı/uyarmalı; Goal'dan çıkış → odak workflow tetikleyicisine dönmeli. |

---

## 5. ARIA / etiketleme

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-16 · Kod · `index.html:13374-13391`, `13495-13545`; karşılaştır `10233-10246` | Command palette `role=listbox` + `role=option`, ama input'ta `aria-activedescendant` yok. Ok tuşları `activeIdx`'i değiştiriyor; ekran okuyucu hangi satırın aktif olduğunu duymuyor. Slash popup'ta aynı mekanizma doğru uygulanmış. | Her option'a `id`, input'a `aria-activedescendant` + `aria-controls`; sonucu live region'a yaz. Kabul: VoiceOver ile ⌘K → ok tuşunda "New session, 1/24" duyulmalı. |
| WEB-17 · Kod · `index.html:8570-8581` | Skills > "Recommend skills for a task" alanında `label`/`aria-label` yok, yalnızca placeholder var. Placeholder odakta kaybolunca alan tamamen adsız kalıyor. | Görünür label veya `aria-label="Görev tanımı"`; butonla ilişki. Kabul: SR alanı "Görev tanımı, metin alanı" diye okumalı. |
| WEB-18 · Kod · `index.html:5175-5201` | Her onay satırındaki butonların erişilebilir adı yalnızca "Approve"/"Deny". Birden fazla onayda SR kullanıcısı hangi araç/oturum için olduğunu ayıramıyor; butonlar tıklamada kilitlenmiyor (WEB-09). | `aria-label = "<araç> · <oturum> onayla/reddet"`; satırı `role=group` + `aria-labelledby` ile bağla. Kabul: 2 onay varken buton listesi her butonu bağlamıyla okumalı. |

---

## 6. Responsive (390 / 768 / 1024)

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-19 · Tarayıcı · `index.html:2281-2289`, `3128-3145` | Sekme şeridi `position:absolute; left:50%`; mutlak konumlandırma yüzünden komşularını itmiyor, yalnızca yazı küçülüyor. 1150 altında etiketler kısalınca şerit ~300px, sağdaki ikon grubu ~235px; 768px'te şerit sağ grubun içine giriyor (720'de alt satıra iniyor, 768'de binmiyor). **Tekrar:** `http://127.0.0.1:7878` → pencereyi 768px yap → "Costs" sekmesi ile ⌘K/quota ikonları çakışır; tıklama hedefi karışır. **Beklenen:** 768'de çakışma yok. | 1100px altında sekmeleri ikinci satıra al veya `max-width` + yatay kaydırma ver. Kabul: 721-800 aralığında hiçbir sekme ikonlarla üst üste binmemeli; 1024'te tek satır kalmalı. |
| WEB-20 · Tarayıcı · `index.html:6288-6318`, `13631-13639` | Agent paneli elle açıldıysa (`agentMapManual`, `6296`) dar görünümde kapanmıyor. 980'in altında açılıp daha da daraltılınca `wasNarrow` zaten true olduğu için `layoutInitialPanels` tekrar çalışmıyor; ≤720'de overlay `min(92vw,390px)` neredeyse tüm ekranı kaplıyor, scrim ve panel içi kapat düğmesi yok. **Tekrar:** 900px'te `]` ile sağ paneli aç → 390px'e küçült → panel açık kalır, konuşma ve besteci görünmez; kapatmak için üstteki ikonu bulmak gerekir. | 980 altına inildiğinde elle açılmış paneli de kapat (veya `agentMapManual` sıfırla); overlay'e scrim + kapat düğmesi. Kabul: 390px'te panel açıkken konuşmaya dönüş tek tıkla ve görünür olmalı. |
| WEB-21 · Tarayıcı · `index.html:1628-1651`, `3134-3140` | `#poll-offline` `top:52px` sabit; ≤720'de toolbar 86px olduğu için banner sekme satırının üstüne biniyor. `white-space:nowrap` + ellipsis + `pointer-events:none` → "son güncelleme" saati kesiliyor, tam metin açılamıyor. **Tekrar:** 390px'te sunucuyu durdur, 3 poll bekle → banner sekmeleri örter, saat "…" ile kesilir. | Banner'ı toolbar yüksekliğine göre konumla, `white-space:normal`. Kabul: 390px'te banner hiçbir kontrolü örtmemeli ve metnin tamamı görünmeli. |

---

## 7. Okunabilirlik

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-22 · Kod · `index.html:6230`, `7285`, `7362`, `7393`, `7785-7787` | Sekme rozetleri farklı birim taşıyor: Chat = event sayısı, Diff = dosya sayısı (bir kod yolunda review dosyası, diğerinde diff dosyası), Checks = üç listenin toplamı, Costs = "$12.34". Aynı görsel dil farklı anlam → yanlış okuma. | Rozet türünü sabitle (yalnızca sayaç) veya birim ipucu ver; Costs rozetini kaldır. Kabul: tüm rozetler aynı türde; hover "12 olay / 5 dosya" demeli. |
| WEB-23 · Kod · `index.html:7812-7820`, `4430-4435` | Maliyet barları toplama göre değil **maksimuma** göre normalize: %100 "en pahalı kalem", toplam içindeki pay değil. Token değerleri "1.2M"/"999.9k" yuvarlanıyor; tam sayı hiçbir yerde yok, `title` da yok. | Payda = toplam; yüzde etiketi; token hücresine `title` ile tam sayı. Kabul: 60/30/10 kalemler → barlar %60/30/10 olmalı; hover tam token sayısını göstermeli. |
| WEB-24 · Kod · `index.html:6596`, `4436-4446`, `5504` | Zaman damgaları yalnızca göreli ("12m", "3h"); mutlak saat sadece `title` içinde, dokunmatik ve klavyeden erişilemez. Uzun oturumda "12m" hangi gün belirsiz. | Göreli + mutlak saat (kısa) veya tıklanabilir popover; `datetime` semantiği. Kabul: mesaj metasında hem "12m" hem "14:32" görünmeli; dokunmatikte de açılmalı. |

---

## 8. Uzun içerik

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-25 · Kod · `web.rs:78`, `1836-1845`; `index.html:6425-6457` | Sunucu tek yanıtta en fazla 2000 event döndürüyor ve `truncated:true` işaretliyor; ilk yüklemede **en eski** event'ler atılıyor. UI bu alanı hiç okumuyor (`grep truncated index.html` → sonuç yok). Uzun oturum sessizce ortadan başlıyor; kullanıcı geçmişin tamamını gördüğünü sanıyor. | `truncated` ise üstte "ilk N mesaj gösterilmiyor — tümünü yükle" + sayfalama. Kabul: 2500 event'li run açılınca uyarı ve düğme görünmeli; tıklayınca 1. event gelmeli. |
| WEB-26 · Kod · `index.html:6514-6528`, `2142-2146`, `6838-7044`, `6157-6166` | Araç çıktısı tam metin olarak `<pre>`'ye konuyor (5 MB çıktı → 5 MB text node); CSS yalnızca 300px yüksekliği kırpıyor, DOM'da tamamı duruyor. Her yeni event'te tüm timeline `replaceChildren` ile yeniden kuruluyor; 20 oturumun tam event listesi bellekte tutuluyor. 5 MB'lık bir çıktı sonrası her 2 sn'lik poll'da tam yeniden render. | Çıktıyı N KB'de kes + "tamamını göster" (talep üzerine); satır sanallaştırma; cache'i baytla sınırla. Kabul: 5 MB çıktıda ilk render <200 ms, DOM'da <2000 satır; "tamamını göster" ile açılmalı. |

---

## 9. Tutarlılık

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-27 · Kod · `index.html:5578-5588`, `5210-5214`, `5507-5509`, `5937-5941` | Aynı rol iki adla: API'de `worker/planner/reviewer/orchestrator`, UI'da `Hunter/Scout/Watchdog/Alpha`. Kullanıcı `--role worker` yazınca "Hunter" görüyor; arama, rozet ve onay metinleri karışık. "Session / run / agent / subagent" de aynı nesne için dönüşümlü kullanılıyor. | Tek sözlük: "Oturum" + rol kimliği; takma adı parantezle göster. Kabul: aynı nesne her yerde aynı adla; "worker" araması "Hunter" rozetli oturumu da bulmalı. |
| WEB-28 · Kod · `index.html:10619-10631`, `6358`, `13316` | Kısayol yardımı "⌘K = Find a message" diyor; gerçekte ⌘K Command Palette açıyor. Find düğmesinin tooltip'i de (`6358`) ⌘K vaat ediyor. Yardım listesinde Esc, Shift+Tab ve ok tuşları yok. | Tek kaynak kısayol tablosu; Find için ⌘F ata; modal ve tooltip aynı tablodan üretilsin. Kabul: ⌘K palette açmalı ve yardımda öyle yazmalı; ⌘F bul'u açmalı. |

---

## 10. İlk açılış / onboarding

| Bulgu | Sorun ve kullanıcıya etkisi | Öneri ve kabul testi |
|---|---|---|
| WEB-29 · Kod · `web.rs:1245-1251`; `index.html:5109-5127`, `12990-13000` | Sunucu `daemon_stale` alanını döndürüyor; UI hiç okumuyor. Eski build çalışırken bağlantı rozeti "Daemon Live" diyor; yalnızca `update_available` üzerinden beliren **Reload** düğmesi (`12994`) onaysız web sunucusunu yeniden başlatıyor ve ne kaybedileceğini söylemiyor. | Rozette "daemon eski build — yeniden başlat" durumu; Reload öncesi onay ve "çalışan görevler kesilecek" uyarısı. Kabul: stale daemon'da rozet "Live" değil "stale" demeli; Reload onay istemeli. |
| WEB-30 · Kod · `index.html:10935-10938`, `10957-10966`, `3561-3571`, `5153-5163`, `4454-4457` | İlk açılışta proje sabit: `cwd`, seçim yok. New Session'daki "Project Root" serbest metin; doğrulama, dizin seçici veya "git deposu olmalı" ipucu yok (oysa `/api/files` başka yerde kullanılıyor, `10085`). Welcome yalnızca "Project: <yol> · Daemon: idle (starts on demand)" diyor; worktree/onay modeli anlatılmıyor. Boş liste metni de ("No sessions match." `5400`) sıfır oturum ile filtre sonucunu ayırmıyor. | Proje seçici + yol doğrulama + git ipucu; ilk açılışta 3 adımlı yönlendirme (proje → oturum → onay). Kabul: geçersiz yol girilince alan hatası görünmeli; sıfır oturumda "İlk oturumu başlat" CTA'sı görünmeli. |

---

## En değerli 10

1. **WEB-03** — "Send now" çalışan görevi sessizce iptal ediyor. Veri kaybı + yanlış etiket; kullanıcı hiç beklemediği anda iş duruyor.
2. **WEB-01** — Merge onaysız ve Diff onayları merge'i bağlamıyor. Kullanıcının "onayladım" inancı yanlış; yanlış kod base branch'e gidiyor.
3. **WEB-25** — 2000 event sınırı ve `truncated` yok sayılıyor; uzun oturum sessizce ortadan başlıyor.
4. **WEB-26** — 5 MB araç çıktısı tam DOM'a giriyor; her poll'da tam yeniden render. UI donuyor, bellek şişiyor.
5. **WEB-06** — Otonom goal loop tek tıkla, maliyet/süre sınırı ve durma koşulu görünmeden başlıyor.
6. **WEB-02** — Toplu merge tek tıkla, sıra/squash/çakışma önizlemesi yok.
7. **WEB-04** — "Rewind here" worktree'yi onaysız geri sarıyor; kaybolacak commit'ler listelenmiyor.
8. **WEB-12** — Kapsam değişiminde eski maliyet rakamları yeni etiketle görünüyor; offline'da ölü onaylar kalıyor.
9. **WEB-20** — Elle açılan agent paneli dar ekranda kapanmıyor, mesaj kutusunu örtüyor.
10. **WEB-19** — 768px'te mutlak konumlu sekme şeridi sağdaki ikon grubuyla çakışıyor.

---

## Doğrulanmayanlar / sınırlar

- 5 MB araç çıktısı ve 2500 event'lik oturum gerçek bir run ile üretilmedi; etki DOM/mantık üzerinden okundu (`adapter.rs` çıktıyı kırpmıyor, `web.rs:78` sınırı uyguluyor).
- Ekran okuyucu davranışı (VoiceOver/NVDA) canlı test edilmedi; ARIA eksikleri kaynak üzerinden tespit edildi.
- Responsive bulguları CSS kuralına dayalı; piksel ölçümü tarayıcıda tekrarlanmalı (WEB-19/20/21 tekrar adımları yazıldı).
- `daemon_stale` senaryosu (eski binary + yeni binary) yeniden üretilmedi; `web.rs:1245` ile UI alanının okunmadığı doğrulandı.
